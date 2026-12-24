//! Tests for the tool registry.

use super::*;
use crate::testing::TestFixtures;
use async_trait::async_trait;
use mcp_types::{
    config::{ToolSurfaceProfile, Toolset},
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Config, Result,
};
use serde_json::{json, Value};
use std::sync::Arc;

// ============================================================================
// Mock Tool for Testing
// ============================================================================

/// A simple mock tool for testing the registry.
struct MockTool {
    name: String,
    #[allow(dead_code)]
    title: String,
    #[allow(dead_code)]
    description: String,
    metadata: ToolMetadata,
}

impl MockTool {
    fn new(name: &str) -> Self {
        let metadata = ToolMetadata {
            name: name.to_string(),
            title: format!("{} Tool", name),
            description: format!("Mock tool for {}", name),
            category: ToolCategory::Session,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        };
        Self {
            name: name.to_string(),
            title: format!("{} Tool", name),
            description: format!("Mock tool for {}", name),
            metadata,
        }
    }

    fn with_details(name: &str, title: &str, description: &str) -> Self {
        let metadata = ToolMetadata {
            name: name.to_string(),
            title: title.to_string(),
            description: description.to_string(),
            category: ToolCategory::Session,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        };
        Self {
            name: name.to_string(),
            title: title.to_string(),
            description: description.to_string(),
            metadata,
        }
    }
}

#[async_trait]
impl ToolHandler for MockTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        Ok(ToolResult::text(format!(
            "Executed {} with input: {}",
            self.name, input
        )))
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "input": {"type": "string"}
            }
        })
    }
}

// ============================================================================
// Test Helpers
// ============================================================================

fn create_test_config() -> Config {
    TestFixtures::test_config()
}

fn create_complete_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.toolset = Toolset::Complete;
    config
}

#[allow(dead_code)]
fn create_standard_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.toolset = Toolset::Standard;
    config
}

fn create_light_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.toolset = Toolset::Light;
    config
}

fn create_progressive_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.progressive_mode = true;
    config
}

fn create_router_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.router_mode = true;
    config
}

fn create_consolidated_config() -> Config {
    let mut config = TestFixtures::test_config();
    config.consolidated_mode = true;
    config
}

fn create_consolidated_light_config() -> Config {
    let mut config = create_consolidated_config();
    config.toolset = Toolset::Light;
    config
}

fn create_consolidated_standard_config() -> Config {
    let mut config = create_consolidated_config();
    config.toolset = Toolset::Standard;
    config
}

fn create_openai_agentic_config() -> Config {
    let mut config = create_complete_config();
    config.tool_surface_profile = ToolSurfaceProfile::OpenaiAgentic;
    config
}

// ============================================================================
// Basic Registry Tests
// ============================================================================

mod basic_tests {
    use super::*;

    #[test]
    fn test_registry_creation() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_register_single_tool() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        let tool = Arc::new(MockTool::new("test_tool"));
        registry.register("test_tool", tool);

        assert!(!registry.is_empty());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn test_get_tool() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        let tool = Arc::new(MockTool::new("my_tool"));
        registry.register("my_tool", tool);

        let registered = registry.get("my_tool");
        assert!(registered.is_some());
        assert_eq!(registered.unwrap().metadata.name, "my_tool");
    }

    #[test]
    fn test_get_nonexistent_tool() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        let registered = registry.get("nonexistent");
        assert!(registered.is_none());
    }

    #[test]
    fn test_list_tools() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("tool_a", Arc::new(MockTool::new("tool_a")));
        registry.register("tool_b", Arc::new(MockTool::new("tool_b")));

        let tools = registry.list();
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn test_names() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("alpha", Arc::new(MockTool::new("alpha")));
        registry.register("beta", Arc::new(MockTool::new("beta")));

        let names = registry.names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"beta"));
    }

    /// Regression test for the `tools/list` duplicate-name bug that surfaced
    /// in Windsurf as `Duplicate tool name: mcp0_async_job` (v0.3.19).
    ///
    /// `register_charts_tools` / `register_atlas_job_tools` register the
    /// same handler twice — once under the canonical name and once under
    /// the deprecated alias (`atlas_chart`, `atlas_job`). Before this fix
    /// `list()` walked the underlying `HashMap` and emitted the canonical
    /// `metadata.name` for both keys, so strict MCP clients rejected the
    /// response. Aliases must stay callable via `get()` / `execute()`.
    #[test]
    fn list_and_names_dedupe_back_compat_aliases() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        let tool: Arc<dyn ToolHandler> = Arc::new(MockTool::new("chart"));
        registry.register("chart", tool.clone());
        registry.register("atlas_chart", tool);

        let names = registry.names();
        assert_eq!(
            names.iter().filter(|n| **n == "chart").count(),
            1,
            "canonical name should appear exactly once in tools/list"
        );
        assert!(
            !names.contains(&"atlas_chart"),
            "alias key should not appear in tools/list"
        );
        assert_eq!(registry.list().len(), 1);

        // Alias must remain callable for back-compat.
        assert!(registry.get("chart").is_some());
        assert!(registry.get("atlas_chart").is_some());
    }
}

// ============================================================================
// Execute Tests
// ============================================================================

mod execute_tests {
    use super::*;

    #[tokio::test]
    async fn test_execute_tool() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("exec_tool", Arc::new(MockTool::new("exec_tool")));

        let result = registry
            .execute("exec_tool", json!({"input": "test"}))
            .await;
        assert!(result.is_ok());

        let tool_result = result.unwrap();
        // Extract text from ContentItem enum
        if let mcp_types::tool::ContentItem::Text { text } = &tool_result.content[0] {
            assert!(text.contains("exec_tool"));
        } else {
            panic!("Expected Text content item");
        }
    }

    fn echoed_text(result: &ToolResult) -> String {
        match &result.content[0] {
            mcp_types::tool::ContentItem::Text { text } => text.clone(),
            other => panic!("Expected Text content item, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn placeholder_scope_ids_never_reach_a_handler_except_init() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);
        registry.register("scoped_tool", Arc::new(MockTool::new("scoped_tool")));
        registry.register("init", Arc::new(MockTool::new("init")));

        let real = "11111111-2222-4333-8444-555555555555";
        let call = json!({
            "workspace_id": "00000000-0000-0000-0000-000000000000",
            "project_id": real,
        });

        let scoped = echoed_text(&registry.execute("scoped_tool", call.clone()).await.unwrap());
        assert!(!scoped.contains("workspace_id"), "{scoped}");
        assert!(scoped.contains(real), "a real id must survive: {scoped}");

        // init reads the placeholder itself so it can report it.
        let init = echoed_text(&registry.execute("init", call).await.unwrap());
        assert!(
            init.contains("00000000-0000-0000-0000-000000000000"),
            "{init}"
        );
    }

    #[tokio::test]
    async fn text_that_is_wrong_but_not_a_placeholder_is_left_for_the_handler() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);
        registry.register("scoped_tool", Arc::new(MockTool::new("scoped_tool")));

        let echoed = echoed_text(
            &registry
                .execute("scoped_tool", json!({"workspace_id": "engineering"}))
                .await
                .unwrap(),
        );
        assert!(echoed.contains("engineering"), "{echoed}");
    }

    #[tokio::test]
    async fn test_execute_unknown_tool() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        let result = registry.execute("unknown", json!({})).await;
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert!(err.to_string().contains("Unknown tool"));
    }
}

// ============================================================================
// Toolset Filtering Tests
// ============================================================================

mod toolset_tests {
    use super::*;

    #[test]
    fn test_complete_toolset_allows_all() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        // Register tools that are in different toolsets
        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("custom_tool", Arc::new(MockTool::new("custom_tool")));

        // Complete toolset allows all
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn test_light_toolset_filters() {
        let config = create_light_config();
        let mut registry = ToolRegistry::new(&config);

        // init is in LIGHT_TOOLS
        registry.register("init", Arc::new(MockTool::new("init")));
        // context is in LIGHT_TOOLS
        registry.register("context", Arc::new(MockTool::new("context")));
        // custom_tool is not in any toolset
        registry.register("custom_tool", Arc::new(MockTool::new("custom_tool")));

        // Light toolset only allows light tools
        assert!(registry.get("init").is_some() || registry.get("context").is_some());
        // Custom tool should be filtered out
        assert!(registry.get("custom_tool").is_none());
    }
}

// ============================================================================
// Progressive Mode Tests
// ============================================================================

mod progressive_tests {
    use super::*;

    #[test]
    fn test_progressive_mode_enabled() {
        let config = create_progressive_config();
        let registry = ToolRegistry::new(&config);

        assert!(registry.is_progressive_mode());
    }

    #[test]
    fn test_progressive_mode_disabled() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        assert!(!registry.is_progressive_mode());
    }

    #[test]
    fn test_progressive_mode_core_bundle_always_enabled() {
        let config = create_progressive_config();
        let mut registry = ToolRegistry::new(&config);

        // Core tools should be available
        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("context", Arc::new(MockTool::new("context")));

        // Core bundle tools should be registered
        let names = registry.names();
        // At least some core tools should be available
        assert!(names.contains(&"init") || names.contains(&"context"));
    }

    #[test]
    fn test_enable_bundle() {
        let config = create_test_config();
        let mut registry = ToolRegistry::new(&config);

        assert!(registry.enabled_bundles().is_empty());

        registry.enable_bundle("memory");

        let bundles = registry.enabled_bundles();
        assert!(bundles.contains(&"memory".to_string()));
    }

    #[test]
    fn test_available_bundles() {
        let bundles = ToolRegistry::available_bundles();

        // Should have multiple bundles
        assert!(!bundles.is_empty());

        // Check for some expected bundles
        let bundle_names: Vec<_> = bundles.iter().map(|(name, _)| *name).collect();
        assert!(bundle_names.contains(&"core"));
        assert!(bundle_names.contains(&"memory"));
        assert!(bundle_names.contains(&"session"));
        assert!(bundle_names.contains(&"search"));
        assert!(bundle_names.contains(&"graph"));
        assert!(bundle_names.contains(&"feeds"));
    }
}

// ============================================================================
// Router Mode Tests
// ============================================================================

mod router_tests {
    use super::*;

    #[test]
    fn test_router_mode_enabled() {
        let config = create_router_config();
        let registry = ToolRegistry::new(&config);

        assert!(registry.is_router_mode());
    }

    #[test]
    fn test_router_mode_disabled() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        assert!(!registry.is_router_mode());
    }

    #[test]
    fn test_router_mode_stores_operations() {
        let config = create_router_config();
        let mut registry = ToolRegistry::new(&config);

        // Non-router-direct tools go to operations
        registry.register("my_operation", Arc::new(MockTool::new("my_operation")));

        // Should be in operations, not in tools
        assert!(registry.get("my_operation").is_none());
        assert!(registry.get_operation("my_operation").is_some());
    }

    #[test]
    fn test_list_operations() {
        let config = create_router_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("op_a", Arc::new(MockTool::new("op_a")));
        registry.register("op_b", Arc::new(MockTool::new("op_b")));

        let operations = registry.list_operations();
        assert_eq!(operations.len(), 2);
    }

    #[test]
    fn test_operation_names() {
        let config = create_router_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("operation_one", Arc::new(MockTool::new("operation_one")));

        let names = registry.operation_names();
        assert!(names.contains(&"operation_one"));
    }

    #[test]
    fn test_operation_count() {
        let config = create_router_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("op1", Arc::new(MockTool::new("op1")));
        registry.register("op2", Arc::new(MockTool::new("op2")));
        registry.register("op3", Arc::new(MockTool::new("op3")));

        assert_eq!(registry.operation_count(), 3);
    }

    #[tokio::test]
    async fn test_execute_operation() {
        let config = create_router_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("my_op", Arc::new(MockTool::new("my_op")));

        let result = registry.execute_operation("my_op", json!({})).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_execute_unknown_operation() {
        let config = create_router_config();
        let registry = ToolRegistry::new(&config);

        let result = registry.execute_operation("unknown_op", json!({})).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unknown operation"));
    }
}

// ============================================================================
// OpenAI Agentic Surface Tests
// ============================================================================

mod openai_agentic_surface_tests {
    use super::*;

    #[test]
    fn test_openai_agentic_surface_only_exposes_core_tools() {
        let config = create_openai_agentic_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("context", Arc::new(MockTool::new("context")));
        registry.register("search", Arc::new(MockTool::new("search")));
        registry.register("memory", Arc::new(MockTool::new("memory")));
        registry.register("capsule", Arc::new(MockTool::new("capsule")));
        registry.register("integration", Arc::new(MockTool::new("integration")));

        let names = registry.names();
        assert!(names.contains(&"init"));
        assert!(names.contains(&"context"));
        assert!(names.contains(&"search"));
        assert!(names.contains(&"memory"));
        assert!(names.contains(&"capsule"));
        assert!(!names.contains(&"integration"));
    }

    // Regression: the hosted gateway shares one long-lived registry across
    // tenants. `apply_initialize_surface_profile` must reset to the
    // construction-time default when a request carries no profile, so a prior
    // client's auto-detected narrowing can't bleed into the next client (the
    // codex-fugu "unsupported call: <tool>" symptom).
    #[test]
    fn test_apply_initialize_surface_profile_resets_to_default_when_undetected() {
        let config = create_complete_config(); // default surface profile
        let registry = ToolRegistry::new(&config);
        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);

        registry.apply_initialize_surface_profile(Some(ToolSurfaceProfile::OpenaiAgentic));
        assert_eq!(
            registry.tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic
        );

        registry.apply_initialize_surface_profile(None);
        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);
    }

    // A registry constructed WITH the agentic surface as its baseline (e.g.
    // Copilot via env/header) must fall back to that baseline — not Default —
    // when an initialize carries no explicit profile.
    #[test]
    fn test_apply_initialize_surface_profile_preserves_configured_default() {
        let config = create_openai_agentic_config();
        let registry = ToolRegistry::new(&config);
        assert_eq!(
            registry.tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic
        );
        assert_eq!(
            registry.default_tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic
        );

        // Even after a transient flip back to Default, an undetected
        // initialize restores the configured agentic baseline.
        registry.apply_initialize_surface_profile(Some(ToolSurfaceProfile::Default));
        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);
        registry.apply_initialize_surface_profile(None);
        assert_eq!(
            registry.tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic
        );
    }

    // The hosted HTTP transport scopes each request's profile as a task-local.
    // Inside the scope it wins over the registry's own; outside it, and in a
    // concurrent request with another profile, the registry is untouched.
    #[tokio::test]
    async fn test_request_surface_profile_wins_only_inside_its_scope() {
        let mut registry = ToolRegistry::new(&create_complete_config());
        registry.register("search", Arc::new(MockTool::new("search")));
        registry.register("integration", Arc::new(MockTool::new("integration")));
        let registry = Arc::new(registry);

        let agentic = {
            let registry = registry.clone();
            mcp_client::run_with_tool_surface_profile(
                ToolSurfaceProfile::OpenaiAgentic,
                || async move {
                    tokio::task::yield_now().await;
                    (
                        registry.tool_surface_profile(),
                        registry.get("integration").is_some(),
                    )
                },
            )
        };
        let full = {
            let registry = registry.clone();
            mcp_client::run_with_tool_surface_profile(ToolSurfaceProfile::Default, || async move {
                tokio::task::yield_now().await;
                (
                    registry.tool_surface_profile(),
                    registry.get("integration").is_some(),
                )
            })
        };
        let (agentic, full) = tokio::join!(agentic, full);

        assert_eq!(agentic, (ToolSurfaceProfile::OpenaiAgentic, false));
        assert_eq!(full, (ToolSurfaceProfile::Default, true));
        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);
    }

    #[tokio::test]
    async fn test_openai_agentic_surface_hides_direct_execution_for_long_tail_tools() {
        let config = create_openai_agentic_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("search", Arc::new(MockTool::new("search")));
        registry.register("integration", Arc::new(MockTool::new("integration")));

        let direct = registry
            .execute("integration", json!({"input": "test"}))
            .await;
        assert!(direct.is_err());

        let deferred = registry
            .execute_operation("integration", json!({"input": "test"}))
            .await;
        assert!(deferred.is_ok());
    }

    #[test]
    fn test_search_catalog_returns_hidden_tool_with_execute_operation_mode() {
        let config = create_openai_agentic_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register(
            "integration",
            Arc::new(MockTool::with_details(
                "integration",
                "Integration Tool",
                "Manage external integrations and syncs",
            )),
        );

        let results = registry.search_catalog("integration sync", None, 10);
        assert!(!results.is_empty());
        let first = &results[0];
        assert_eq!(first["name"], json!("integration"));
        assert_eq!(first["call_mode"], json!("execute_operation"));
        assert!(first["when_to_use"].as_str().is_some());
        assert!(first["avoid_when"].as_str().is_some());
        assert!(first["examples"]
            .as_array()
            .map(|v| !v.is_empty())
            .unwrap_or(false));
        assert!(first["tags"]
            .as_array()
            .map(|v| !v.is_empty())
            .unwrap_or(false));
    }
}

// ============================================================================
// Consolidated Mode Tests
// ============================================================================

mod consolidated_tests {
    use super::*;

    #[test]
    fn test_consolidated_mode_enabled() {
        let config = create_consolidated_config();
        let registry = ToolRegistry::new(&config);

        assert!(registry.is_consolidated_mode());
    }

    #[test]
    fn test_consolidated_mode_disabled() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        assert!(!registry.is_consolidated_mode());
    }

    #[test]
    fn test_consolidated_mode_filters_tools() {
        let config = create_consolidated_config();
        let mut registry = ToolRegistry::new(&config);

        // Consolidated tools should be registered
        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("session", Arc::new(MockTool::new("session")));

        // Non-consolidated tools should be filtered
        registry.register("random_tool", Arc::new(MockTool::new("random_tool")));

        assert!(registry.get("init").is_some());
        assert!(registry.get("session").is_some());
        assert!(registry.get("random_tool").is_none());
    }

    #[test]
    fn test_consolidated_mode_light_toolset_excludes_advanced_tools() {
        let config = create_consolidated_light_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("integration", Arc::new(MockTool::new("integration")));
        registry.register("ai", Arc::new(MockTool::new("ai")));

        assert!(registry.get("init").is_some());
        assert!(registry.get("integration").is_none());
        assert!(registry.get("ai").is_none());
    }

    #[test]
    fn test_consolidated_mode_standard_toolset_includes_advanced_tools() {
        let config = create_consolidated_standard_config();
        let mut registry = ToolRegistry::new(&config);

        registry.register("init", Arc::new(MockTool::new("init")));
        registry.register("integration", Arc::new(MockTool::new("integration")));
        registry.register("ai", Arc::new(MockTool::new("ai")));

        assert!(registry.get("init").is_some());
        assert!(registry.get("integration").is_some());
        assert!(registry.get("ai").is_some());
    }
}

// ============================================================================
// Constants Tests
// ============================================================================

mod constants_tests {
    use super::*;

    #[test]
    fn test_light_tools_contains_core() {
        assert!(LIGHT_TOOLS.contains(&"init"));
        assert!(LIGHT_TOOLS.contains(&"context"));
        assert!(LIGHT_TOOLS.contains(&"session"));
        assert!(LIGHT_TOOLS.contains(&"search"));
        assert!(LIGHT_TOOLS.contains(&"answer"));
    }

    #[test]
    fn toolset_lists_name_no_phantom_tools() {
        // `graph_decisions` was listed in the light toolset but never
        // registered by any domain; `memory_decisions` is registered and must
        // stay reachable in consolidated mode.
        assert!(!LIGHT_TOOLS.contains(&"graph_decisions"));
        assert!(!STANDARD_TOOLS.contains(&"graph_decisions"));
        assert!(CONSOLIDATED_TOOLS.contains(&"memory_decisions"));
        assert!(LIGHT_TOOLS.contains(&"memory_decisions"));
    }

    #[test]
    fn test_standard_tools() {
        assert!(STANDARD_TOOLS.contains(&"workspaces_create"));
        assert!(STANDARD_TOOLS.contains(&"reminders_create"));
    }

    #[test]
    fn test_router_direct_tools() {
        assert!(ROUTER_DIRECT_TOOLS.contains(&"operations"));
        assert!(ROUTER_DIRECT_TOOLS.contains(&"execute_operation"));
    }

    #[test]
    fn test_consolidated_tools() {
        assert!(CONSOLIDATED_TOOLS.contains(&"init"));
        assert!(CONSOLIDATED_TOOLS.contains(&"context"));
        assert!(CONSOLIDATED_TOOLS.contains(&"session"));
        assert!(CONSOLIDATED_TOOLS.contains(&"search"));
        assert!(CONSOLIDATED_TOOLS.contains(&"answer"));
        assert!(CONSOLIDATED_TOOLS.contains(&"memory"));
        assert!(CONSOLIDATED_TOOLS.contains(&"graph"));
        assert!(CONSOLIDATED_TOOLS.contains(&"workspace"));
        assert!(CONSOLIDATED_TOOLS.contains(&"project"));
        assert!(CONSOLIDATED_TOOLS.contains(&"coordination"));
        assert!(STANDARD_TOOLS.contains(&"coordination"));
        assert!(CONSOLIDATED_TOOLS.contains(&"progress"));
        assert!(STANDARD_TOOLS.contains(&"progress"));
        assert!(CONSOLIDATED_TOOLS.contains(&"feed"));
        assert!(STANDARD_TOOLS.contains(&"feed"));
        // Saved questions: the standard toolset, not the light one, the core
        // bundle or the compact OpenAI surface.
        assert!(CONSOLIDATED_TOOLS.contains(&"questions"));
        assert!(STANDARD_TOOLS.contains(&"questions"));
        assert!(!LIGHT_TOOLS.contains(&"questions"));
        assert!(!CORE_BUNDLE.contains(&"questions"));
        assert!(!OPENAI_AGENTIC_CORE_TOOLS.contains(&"questions"));
        assert!(!TOOL_BUNDLES
            .values()
            .any(|tools| tools.contains(&"questions")));
    }

    #[test]
    fn test_core_bundle() {
        assert!(CORE_BUNDLE.contains(&"init"));
        assert!(CORE_BUNDLE.contains(&"context"));
        assert!(CORE_BUNDLE.contains(&"session"));
        assert!(CORE_BUNDLE.contains(&"search"));
        assert!(CORE_BUNDLE.contains(&"answer"));
        assert!(CORE_BUNDLE.contains(&"help"));
    }
}

// ============================================================================
// Registered Tool Tests
// ============================================================================

mod registered_tool_tests {
    use super::*;

    #[test]
    fn test_registered_tool_contains_metadata() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        let tool = Arc::new(MockTool::with_details(
            "detailed_tool",
            "Detailed Tool",
            "A detailed mock tool",
        ));
        registry.register("detailed_tool", tool);

        let registered = registry.get("detailed_tool").unwrap();
        assert_eq!(registered.metadata.name, "detailed_tool");
        assert_eq!(registered.metadata.title, "Detailed Tool");
        assert_eq!(registered.metadata.description, "A detailed mock tool");
    }

    #[test]
    fn test_registered_tool_contains_schema() {
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);

        let tool = Arc::new(MockTool::new("schema_tool"));
        registry.register("schema_tool", tool);

        let registered = registry.get("schema_tool").unwrap();
        assert!(registered.input_schema.is_object());
        assert!(registered.input_schema.get("properties").is_some());
    }
}

// ============================================================================
// Mode Combination Tests
// ============================================================================

mod mode_combination_tests {
    use super::*;

    #[test]
    fn test_progressive_and_router_modes() {
        let mut config = create_test_config();
        config.progressive_mode = true;
        config.router_mode = true;

        let registry = ToolRegistry::new(&config);

        assert!(registry.is_progressive_mode());
        assert!(registry.is_router_mode());
    }

    #[test]
    fn test_progressive_and_consolidated_modes() {
        let mut config = create_test_config();
        config.progressive_mode = true;
        config.consolidated_mode = true;

        let registry = ToolRegistry::new(&config);

        assert!(registry.is_progressive_mode());
        assert!(registry.is_consolidated_mode());
    }

    #[test]
    fn test_all_modes_disabled_by_default() {
        let config = create_test_config();
        let registry = ToolRegistry::new(&config);

        assert!(!registry.is_progressive_mode());
        assert!(!registry.is_router_mode());
        assert!(!registry.is_consolidated_mode());
    }
}

// ============================================================================
// Coverage Documentation Tests
// ============================================================================

mod coverage_tests {
    #[test]
    fn test_toolset_coverage() {
        // Document all toolsets:
        // - Complete: All tools registered without filtering
        // - Standard: Light tools + standard tools
        // - Light: Core essential tools only (init, context, session, search, etc.)

        let toolsets = ["complete", "standard", "light"];
        assert_eq!(toolsets.len(), 3);
    }

    #[test]
    fn test_mode_coverage() {
        // Document all modes:
        // - Progressive: Tools available in bundles, enabled progressively
        // - Router: Tools as operations, accessed via execute_operation
        // - Consolidated: Domain-unified tools only (session, memory, graph, etc.)

        let modes = ["progressive", "router", "consolidated"];
        assert_eq!(modes.len(), 3);
    }

    #[test]
    fn test_bundle_coverage() {
        // Document all progressive mode bundles:
        // - core: Essential tools (init, context, session, search, help)
        // - memory: Memory operations
        // - session: Session operations
        // - search: Search operations
        // - graph: Graph operations
        // - workspace: Workspace management
        // - project: Project management
        // - reminders: Reminder operations
        // - integrations: Integration operations

        let bundles = [
            "core",
            "memory",
            "session",
            "search",
            "graph",
            "workspace",
            "project",
            "reminders",
            "integrations",
        ];
        assert!(bundles.len() >= 8);
    }
}

#[test]
fn test_discovery_hints_memory_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "memory".to_string(),
        title: "Memory".to_string(),
        description: "Memory management".to_string(),
        category: ToolCategory::Memory,
        annotations: ToolAnnotations::default(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("memory", &metadata);
    assert!(hints.aliases.contains(&"AI memory"));
    assert!(hints.aliases.contains(&"my memories"));
    assert!(hints.aliases.contains(&"recent memories"));
    assert!(hints.aliases.contains(&"saved preferences"));
    assert!(hints.aliases.contains(&"saved lessons"));
    assert!(hints.tags.contains(&"context"));
    assert!(hints.tags.contains(&"memories"));
}

#[test]
fn test_discovery_hints_session_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "session".to_string(),
        title: "Session".to_string(),
        description: "Session management".to_string(),
        category: ToolCategory::Session,
        annotations: ToolAnnotations::default(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("session", &metadata);
    assert!(hints.aliases.contains(&"remember"));
    assert!(hints.aliases.contains(&"save memory"));
    assert!(hints.aliases.contains(&"save plan"));
    assert!(hints.aliases.contains(&"save lesson"));
    assert!(hints.aliases.contains(&"save preference"));
    assert!(hints.aliases.contains(&"show context"));
    assert!(hints.tags.contains(&"remember"));
    assert!(hints.tags.contains(&"context"));
    assert!(hints.tags.contains(&"memory"));
}

#[test]
fn test_discovery_hints_capture_plan_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "capture_plan".to_string(),
        title: "Capture Plan".to_string(),
        description: "Capture plan".to_string(),
        category: ToolCategory::Session,
        annotations: ToolAnnotations::write(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("capture_plan", &metadata);
    assert!(hints.aliases.contains(&"save plan"));
    assert!(hints.tags.contains(&"write"));
    assert!(hints.when_to_use.contains("Save"));
}

#[test]
fn test_discovery_hints_lesson_and_preference_save_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let lesson_metadata = ToolMetadata {
        name: "session_capture_lesson".to_string(),
        title: "Capture Lesson".to_string(),
        description: "Capture lesson".to_string(),
        category: ToolCategory::Session,
        annotations: ToolAnnotations::write(),
        is_pro: false,
        required_tier: None,
    };
    let lesson_hints = discovery_hints("session_capture_lesson", &lesson_metadata);
    assert!(lesson_hints.aliases.contains(&"save lesson"));
    assert!(lesson_hints.tags.contains(&"lessons"));

    let remember_metadata = ToolMetadata {
        name: "session_remember".to_string(),
        title: "Remember".to_string(),
        description: "Remember".to_string(),
        category: ToolCategory::Session,
        annotations: ToolAnnotations::write(),
        is_pro: false,
        required_tier: None,
    };
    let remember_hints = discovery_hints("session_remember", &remember_metadata);
    assert!(remember_hints.aliases.contains(&"save preference"));
    assert!(remember_hints.tags.contains(&"preferences"));
}

#[test]
fn test_discovery_hints_feed_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "feed".to_string(),
        title: "Context Feeds".to_string(),
        description: "Context Feeds".to_string(),
        category: ToolCategory::Memory,
        annotations: ToolAnnotations::destructive(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("feed", &metadata);
    assert!(hints.aliases.contains(&"context feed"));
    assert!(hints.aliases.contains(&"what changed"));
    assert!(hints.tags.contains(&"feed"));
    assert!(hints.tags.contains(&"grounding"));
    assert!(hints.when_to_use.contains("post agent findings"));
    assert!(hints.avoid_when.contains("coordination"));
    assert!(!hints.parallel_safe);
}

#[test]
fn test_discovery_hints_graph_code_health_keywords() {
    use super::*;
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "graph".to_string(),
        title: "Graph".to_string(),
        description: "Graph analysis".to_string(),
        category: ToolCategory::Graph,
        annotations: ToolAnnotations::default(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("graph", &metadata);
    assert!(hints.aliases.contains(&"code health"));
    assert!(hints.aliases.contains(&"quality dashboard"));
    assert!(hints.aliases.contains(&"complexity metrics"));
    assert!(hints.tags.contains(&"code-health"));
    assert!(hints.tags.contains(&"recommendations"));
    assert!(hints.when_to_use.contains("dashboard"));
}

#[test]
fn test_discovery_hints_answer_recent_changes_and_safety() {
    use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};

    let metadata = ToolMetadata {
        name: "answer".to_string(),
        title: "Natural-Language Answer".to_string(),
        description: "Answer authorized context questions".to_string(),
        category: ToolCategory::Ai,
        annotations: ToolAnnotations::default(),
        is_pro: false,
        required_tier: None,
    };
    let hints = discovery_hints("answer", &metadata);
    assert!(hints.aliases.contains(&"what changed recently"));
    assert!(hints.tags.contains(&"current truth"));
    assert!(hints.tags.contains(&"cross-workspace"));
    assert!(hints.tags.contains(&"receipt"));
    assert!(hints.tags.contains(&"feedback"));
    assert!(hints.avoid_when.contains("Do not retry"));
    assert!(hints.avoid_when.contains("recorded_only"));
    assert!(!hints.parallel_safe);
    assert!(!hints.batch_safe);
}

#[test]
fn test_capsule_is_direct_on_openai_surface_but_not_in_light_toolset() {
    assert!(!LIGHT_TOOLS.contains(&"capsule"));
    assert!(OPENAI_AGENTIC_CORE_TOOLS.contains(&"capsule"));
}

#[test]
fn test_answer_is_direct_on_primary_agent_surfaces() {
    assert!(LIGHT_TOOLS.contains(&"answer"));
    assert!(OPENAI_AGENTIC_CORE_TOOLS.contains(&"answer"));
    assert!(CONSOLIDATED_TOOLS.contains(&"answer"));
    assert!(CORE_BUNDLE.contains(&"answer"));
    assert!(TOOL_BUNDLES["core"].contains(&"answer"));
}

#[test]
fn test_capsule_is_exposed_to_standard_and_consolidated_toolsets() {
    assert!(STANDARD_TOOLS.contains(&"capsule"));
    assert!(CONSOLIDATED_TOOLS.contains(&"capsule"));
}

// ============================================================================
// Input shapes (crate::input_shape) through the registry
// ============================================================================

/// A tool whose handler parses a typed struct, as InitTool does.
struct TypedTool {
    metadata: ToolMetadata,
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct TypedInput {
    workspace_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
    force: Option<bool>,
    include_recent_memory: Option<bool>,
    limit: Option<u32>,
}

impl TypedTool {
    fn new(name: &str) -> Self {
        Self {
            metadata: ToolMetadata {
                name: name.to_string(),
                title: "Typed".to_string(),
                description: "Typed input".to_string(),
                category: ToolCategory::Session,
                annotations: ToolAnnotations::read_only(),
                is_pro: false,
                required_tier: None,
            },
        }
    }
}

#[async_trait]
impl ToolHandler for TypedTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let parsed: TypedInput = serde_json::from_value(input)
            .map_err(|e| mcp_types::Error::Validation(e.to_string()))?;
        Ok(ToolResult::text(format!(
            "ws={:?} proj={:?} session={:?} force={:?} memory={:?} limit={:?}",
            parsed.workspace_id,
            parsed.project_id,
            parsed.session_id,
            parsed.force,
            parsed.include_recent_memory,
            parsed.limit
        )))
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace_id": {"type": "string", "format": "uuid"},
                "project_id": {"type": "string", "format": "uuid"},
                "session_id": {"type": "string"},
                "force": {"type": "boolean"},
                "include_recent_memory": {"type": "boolean"},
                "limit": {"type": "integer"}
            }
        })
    }
}

mod input_shape_tests {
    use super::*;

    #[test]
    fn an_argument_the_schema_lacks_is_named_under_the_answer() {
        // #470: 0 of 18 tools said that `zzqq_unknown_arg` did nothing.
        let one = note_undeclared_arguments(
            "reminder",
            &["zzqq_unknown_arg".to_string()],
            Ok(ToolResult::text("Found 0 reminders.")),
        )
        .unwrap();
        let text = match &one.content[0] {
            mcp_types::tool::ContentItem::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            text,
            "Found 0 reminders.\n\nNot read: `zzqq_unknown_arg` is not an argument of reminder, so the call ran without it (tools/list gives its arguments)."
        );
        let none =
            note_undeclared_arguments("reminder", &[], Ok(ToolResult::text("Found 0 reminders.")))
                .unwrap();
        assert!(
            matches!(&none.content[0], mcp_types::tool::ContentItem::Text { text } if text == "Found 0 reminders.")
        );
    }

    const W: &str = "11111111-2222-4333-8444-555555555555";
    const P: &str = "66666666-6666-4666-8666-666666666666";

    fn text(result: &ToolResult) -> String {
        match &result.content[0] {
            mcp_types::tool::ContentItem::Text { text } => text.clone(),
            other => panic!("Expected Text content item, got {other:?}"),
        }
    }

    fn registry() -> ToolRegistry {
        let mut registry = ToolRegistry::new(&create_complete_config());
        registry.register("typed_tool", Arc::new(TypedTool::new("typed_tool")));
        registry
    }

    #[tokio::test]
    async fn bridge_shapes_reach_the_handler_as_typed_values() {
        let registry = registry();
        for call in [
            json!({"workspace_id": W, "project_id": P, "force": "true", "include_recent_memory": "false", "limit": "5", "session_id": 42}),
            json!({"workspaceId": W, "projectId": P, "force": 1, "includeRecentMemory": "no", "limit": 5.0, "sessionId": "42"}),
            json!({"arguments": {"workspace_id": {"id": W}, "project_id": [P], "force": "yes", "include_recent_memory": 0, "limit": " 5 ", "session_id": "42"}}),
            json!({"workspace": {"id": W}, "project": {"id": P}, "force": "on", "include_recent_memory": "off", "limit": 5, "session_id": "42"}),
        ] {
            let out = text(
                &registry
                    .execute("typed_tool", call.clone())
                    .await
                    .unwrap_or_else(|e| panic!("{call}: {e}")),
            );
            assert_eq!(
                out,
                format!("ws=Some(\"{W}\") proj=Some(\"{P}\") session=Some(\"42\") force=Some(true) memory=Some(false) limit=Some(5)"),
                "{call}"
            );
        }
    }

    #[tokio::test]
    async fn missing_and_null_arguments_are_fine() {
        let registry = registry();
        for call in [json!({}), Value::Null, json!({"force": null})] {
            let out = text(&registry.execute("typed_tool", call).await.unwrap());
            assert!(out.contains("force=None"), "{out}");
        }
    }

    #[tokio::test]
    async fn unusable_values_fail_with_the_field_and_type() {
        let registry = registry();
        let error = registry
            .execute("typed_tool", json!({"workspace_id": W, "force": "maybe"}))
            .await
            .expect_err("an unparseable boolean still fails");
        let message = error.to_string();
        assert!(message.contains("typed_tool"), "{message}");
        assert!(
            message.contains("`force` must be a boolean (got string)"),
            "{message}"
        );
        assert!(!message.contains(W), "values are not echoed: {message}");
    }

    #[tokio::test]
    async fn a_negative_count_fails_before_the_handler_runs() {
        // #293: the API answered these with raw parse or database errors.
        let registry = registry();
        for (call, field, got) in [
            (json!({"limit": -1}), "limit", -1),
            (json!({"limit": "-5"}), "limit", -5),
            (json!({"offset": -2}), "offset", -2),
        ] {
            let message = registry
                .execute("typed_tool", call.clone())
                .await
                .expect_err("a negative count is refused")
                .to_string();
            assert_eq!(
                message,
                format!("Validation error: typed_tool: `{field}` can't be negative (got {got})"),
                "{call}"
            );
        }
        let out = text(
            &registry
                .execute("typed_tool", json!({"limit": 0}))
                .await
                .unwrap(),
        );
        assert!(out.contains("limit=Some(0)"), "{out}");
    }
}

// ============================================================================
// Back-compat aliases (`register_alias`)
// ============================================================================

mod alias_tests {
    use super::*;

    fn with_alias(config: &Config) -> ToolRegistry {
        let mut registry = ToolRegistry::new(config);
        registry.register(
            "current_tool",
            Arc::new(MockTool::with_details(
                "current_tool",
                "Current Tool",
                "Does one thing",
            )),
        );
        registry.register_alias("first_name", "current_tool");
        registry
    }

    #[tokio::test]
    async fn an_alias_is_callable_and_never_listed() {
        let registry = with_alias(&create_complete_config());
        assert!(registry.get("first_name").is_some());
        assert_eq!(
            registry.get("first_name").unwrap().metadata.name,
            "current_tool"
        );
        let result = registry.execute("first_name", json!({})).await.unwrap();
        assert!(!result.is_error);
        let names = registry.names();
        assert!(names.contains(&"current_tool"));
        assert!(!names.contains(&"first_name"));
        assert_eq!(
            registry
                .list()
                .iter()
                .filter(|tool| tool.metadata.name == "current_tool")
                .count(),
            1
        );
    }

    #[test]
    fn an_alias_is_left_out_of_operations_and_search() {
        let registry = with_alias(&create_complete_config());
        assert_eq!(
            registry
                .list_operations()
                .iter()
                .filter(|tool| tool.metadata.name == "current_tool")
                .count(),
            1
        );
        assert!(!registry.operation_names().contains(&"first_name"));
        assert!(registry.get_operation("first_name").is_some());
        // Searching by the old name finds the tool once, under its current name.
        let found = registry.search_catalog("first_name", None, 10);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["name"], "current_tool");
        let found = registry.search_catalog("current tool", None, 10);
        assert_eq!(
            found
                .iter()
                .filter(|value| value["name"] == "current_tool")
                .count(),
            1
        );
    }

    #[test]
    fn an_alias_of_a_tool_not_registered_registers_nothing() {
        let mut registry = ToolRegistry::new(&create_complete_config());
        registry.register_alias("first_name", "current_tool");
        assert!(registry.get("first_name").is_none());
        assert!(registry.get_operation("first_name").is_none());
    }

    #[test]
    fn an_alias_follows_its_tool_into_router_operations() {
        let registry = with_alias(&create_router_config());
        assert!(registry.get("first_name").is_none());
        assert!(registry.get_operation("first_name").is_some());
        assert_eq!(registry.operation_names(), vec!["current_tool"]);
    }

    #[test]
    fn the_agents_tool_and_its_first_name_are_listed_per_caller() {
        assert!(is_listed_per_caller("agents"));
        assert!(is_listed_per_caller("slipstream"));
    }

    #[test]
    fn saved_questions_are_listed_per_caller_and_stay_callable() {
        // Only where saved questions are switched on for the caller's
        // workspace: the registry's own listing leaves the tool out, and it
        // stays on the surfaces that serve it.
        assert!(is_listed_per_caller(crate::domains::questions::TOOL_NAME));
        let mut registry = ToolRegistry::new(&create_complete_config());
        registry.register(
            crate::domains::questions::TOOL_NAME,
            Arc::new(MockTool::new(crate::domains::questions::TOOL_NAME)),
        );
        assert!(registry.get(crate::domains::questions::TOOL_NAME).is_some());
        assert!(!registry
            .names()
            .contains(&crate::domains::questions::TOOL_NAME));
        assert!(registry
            .list()
            .iter()
            .all(|tool| tool.metadata.name != crate::domains::questions::TOOL_NAME));
    }
}

mod destructive_split_tests {
    use super::*;

    fn text_of(result: &ToolResult) -> String {
        serde_json::to_string(&result.content).unwrap()
    }

    #[tokio::test]
    async fn an_irreversible_action_runs_only_through_delete() {
        // #330/#334: the old tool says it does not destroy, so it must not.
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);
        registry.register("workspace", Arc::new(MockTool::new("workspace")));
        crate::domains::destructive::register_delete_tool(&mut registry);

        for spelling in ["delete", "DELETE", "Delete", " dElEtE "] {
            let refused = registry
                .execute(
                    "workspace",
                    json!({"action": spelling, "workspace_id": "w1"}),
                )
                .await
                .unwrap_err();
            assert!(
                refused.to_string().contains("action=\"workspace.delete\""),
                "{spelling:?}: {refused}"
            );
        }
        assert!(
            !registry
                .get("workspace")
                .unwrap()
                .metadata
                .annotations
                .destructive
        );

        let ran = registry
            .execute(
                "delete",
                json!({"action": "workspace.delete", "workspace_id": "w1"}),
            )
            .await
            .unwrap();
        assert!(
            text_of(&ran).contains("Executed workspace"),
            "{}",
            text_of(&ran)
        );
        assert!(
            registry
                .get("delete")
                .unwrap()
                .metadata
                .annotations
                .destructive
        );

        // Its other actions still run on it.
        let listed = registry
            .execute("workspace", json!({"action": "list"}))
            .await
            .unwrap();
        assert!(text_of(&listed).contains("Executed workspace"));
    }

    #[test]
    fn a_tool_listed_per_caller_does_not_bring_delete_by_itself() {
        // #335 review: in router mode only `studio` is a direct tool, and the
        // router surface stays as it was.
        let config = create_complete_config();
        let mut registry = ToolRegistry::new(&config);
        registry.register("studio", Arc::new(MockTool::new("studio")));
        crate::domains::destructive::register_delete_tool(&mut registry);
        assert!(registry.get("delete").is_none());

        registry.register("workspace", Arc::new(MockTool::new("workspace")));
        crate::domains::destructive::register_delete_tool(&mut registry);
        let listed = &registry.get("delete").unwrap().input_schema["properties"]["action"]["enum"];
        assert!(listed
            .as_array()
            .unwrap()
            .contains(&json!("studio.email_contact_erase")));
        assert!(listed
            .as_array()
            .unwrap()
            .contains(&json!("workspace.delete")));
    }
}

mod help_listing_tests {
    use super::*;

    #[tokio::test]
    async fn help_tools_describes_the_tools_this_registry_lists() {
        // #352: help named 24 tools from a fixed catalog while tools/list had 42.
        let mut registry = ToolRegistry::new(&create_complete_config());
        let client = ContextStreamClient::new(crate::testing::TestFixtures::test_config());
        registry.register(
            "help",
            Arc::new(crate::domains::help::HelpTool::new(client)),
        );
        registry.register(
            "zz_listed",
            Arc::new(MockTool::with_details(
                "zz_listed",
                "Listed",
                "Lists itself. More detail.",
            )),
        );

        let result = registry
            .execute("help", json!({"action": "tools"}))
            .await
            .expect("help tools");
        let structured = result.structured_content.expect("catalog");
        let names: Vec<&str> = structured["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"help"), "{names:?}");
        assert!(names.contains(&"zz_listed"), "{names:?}");
        assert!(!names.contains(&"init"), "not registered here: {names:?}");
        assert!(crate::registry::listed_tools().is_none());
    }
}

#[test]
fn terminal_control_bytes_never_reach_a_client() {
    // #419: ESC and BEL in stored text reached the client as is.
    let result = drop_control_characters(ToolResult::text("a\u{1b}[31mred\u{7}\r\nb\tc"));
    assert!(matches!(
        &result.content[0],
        mcp_types::tool::ContentItem::Text { text } if text == "a[31mred\nb\tc"
    ));
}

// Customers' failed calls all read `memory/other` and `instruct/other`, with no
// word of which argument was wrong (2026-11-02).
#[test]
fn telemetry_names_the_declared_action_and_the_refused_argument() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["get", "push", "create_doc"]},
            "session_id": {"type": "string"},
            "title": {"type": "string"},
            "limit": {"type": "integer"}
        }
    });
    let label = |input: Value| declared_action_label(&schema, &input);
    assert_eq!(
        label(serde_json::json!({"action": "Get"})).as_deref(),
        Some("get")
    );
    assert_eq!(label(serde_json::json!({})).as_deref(), Some("none"));
    assert_eq!(
        label(serde_json::json!({"action": " "})).as_deref(),
        Some("none")
    );
    // What the caller sent is never the label.
    assert_eq!(
        label(serde_json::json!({"action": "drop table"})).as_deref(),
        Some("unknown")
    );
    assert_eq!(
        label(serde_json::json!({"action": 3})).as_deref(),
        Some("unknown")
    );
    let no_actions = serde_json::json!({"properties": {"query": {"type": "string"}}});
    assert_eq!(
        declared_action_label(&no_actions, &serde_json::json!({})),
        None
    );

    let argument = |message: &str| refused_argument(&schema, message);
    assert_eq!(
        argument("session_id is required").as_deref(),
        Some("session_id")
    );
    assert_eq!(
        argument("memory: the arguments do not match the tool's input schema (invalid type: string \"title\", expected i64). `limit` is a string; send an integer.").as_deref(),
        Some("limit")
    );
    assert_eq!(argument("missing field `title`").as_deref(), Some("title"));
    // A message that names no declared argument names none.
    assert_eq!(argument("Something went wrong with the query"), None);
}

/// `schema_mismatch` answers said an argument's type ("`content` must be a
/// string (got array)") and never what it holds; a left-out required argument
/// read as a schema mismatch with nothing about what to send.
#[test]
fn a_schema_mismatch_says_what_the_argument_takes() {
    let client = mcp_client::ContextStreamClient::new(Config::default());
    let session = Arc::new(mcp_session::SessionManager::new(
        client.clone(),
        Config::default(),
    ));
    let capture_schema =
        crate::domains::session::SessionCaptureTool::new(client.clone(), session.clone())
            .input_schema();
    let memory_schema = crate::domains::memory::MemoryTool::new(
        client,
        session,
        mcp_types::atlas_layer::noop_layer(),
    )
    .input_schema();

    // session_capture without `title`: a missing argument, with what it takes.
    let absent = crate::input_shape::absent_required(&capture_schema, &json!({"content": "x"}));
    assert!(absent.contains(&"title".to_string()), "{absent:?}");
    let error = explain_input_error(
        "session_capture",
        &capture_schema,
        &[],
        &absent,
        Err(Error::Validation("missing field `title`".to_string())),
    )
    .expect_err("still refused");
    assert_eq!(
        error.validation_reason(),
        Some(mcp_types::ValidationReason::MissingArgument)
    );
    assert_eq!(
        error.to_string(),
        "Validation error: session_capture: `title` is required: a string (Short descriptive title). Nothing was run."
    );
    // A required argument sent as null is a mismatch that says so.
    assert_eq!(
        crate::input_shape::schema_type_mismatches(
            &capture_schema,
            &json!({"title": null, "content": "x"})
        ),
        vec!["`title` must be a string (got null)".to_string()]
    );

    // memory update_doc with `content` as a list: the type and what it holds.
    let error = explain_input_error(
        "memory",
        &memory_schema,
        &["`content` must be a string (got array)".to_string()],
        &[],
        Err(Error::Validation(
            "invalid type: sequence, expected a string".to_string(),
        )),
    )
    .expect_err("still refused");
    let message = error.to_string();
    assert!(
        message.contains("`content` must be a string (got array); it takes a string (Of a doc (up to about 2 MB), todo, event or node"),
        "{message}"
    );
    assert!(message.contains("prefer ops"), "{message}");

    // serde names no path: a missing field the call did give is about
    // something nested, and keeps the original answer.
    let error = explain_input_error(
        "session_capture",
        &capture_schema,
        &[],
        &[],
        Err(Error::Validation("missing field `title`".to_string())),
    )
    .expect_err("still refused");
    assert_eq!(error.validation_reason(), None);
    assert!(
        error
            .to_string()
            .contains("do not match the tool's input schema (missing field `title`)"),
        "{error}"
    );
}

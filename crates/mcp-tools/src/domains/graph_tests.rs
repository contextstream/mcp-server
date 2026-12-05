//! Tests for graph domain tools.

use super::*;
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_types::tool::ToolCategory;
use serde_json::json;

// ============================================================================
// Test Helpers
// ============================================================================

fn create_mock_client() -> ContextStreamClient {
    ContextStreamClient::new(TestFixtures::test_config())
}

// ============================================================================
// Metadata Tests
// ============================================================================

mod metadata_tests {
    use super::{create_mock_client, ToolCategory, ToolHandler};
    use super::{GraphDependenciesTool, GraphImpactTool, GraphRelatedTool, GraphTool};

    #[test]
    fn test_graph_related_tool_metadata() {
        let client = create_mock_client();
        let tool = GraphRelatedTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "graph_related");
        assert_eq!(metadata.title, "Find Related Code");
        assert!(metadata.description.contains("related"));
        assert_eq!(metadata.category, ToolCategory::Graph);
        assert!(metadata.annotations.read_only);
        assert!(!metadata.annotations.destructive);
        assert!(!metadata.is_pro);
        assert_eq!(metadata.required_tier, Some("lite".to_string()));
    }

    #[test]
    fn test_graph_dependencies_tool_metadata() {
        let client = create_mock_client();
        let tool = GraphDependenciesTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "graph_dependencies");
        assert_eq!(metadata.title, "Analyze Dependencies");
        assert!(metadata.description.contains("dependencies"));
        assert_eq!(metadata.category, ToolCategory::Graph);
        assert!(metadata.annotations.read_only);
        assert!(!metadata.annotations.destructive);
        assert!(!metadata.annotations.requires_confirmation);
    }

    #[test]
    fn test_graph_impact_tool_metadata() {
        let client = create_mock_client();
        let tool = GraphImpactTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "graph_impact");
        assert_eq!(metadata.title, "Impact Analysis");
        assert!(metadata.description.contains("impact"));
        assert_eq!(metadata.category, ToolCategory::Graph);
    }

    #[test]
    fn test_unified_graph_tool_metadata() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "graph");
        assert_eq!(metadata.title, "Code Graph Analysis");
        assert!(metadata.description.contains("dependencies"));
        assert!(metadata.description.contains("impact"));
        assert!(metadata.description.contains("call_path"));
        assert!(metadata.description.contains("circular_dependencies"));
        assert!(metadata.description.contains("unused_code"));
        assert!(metadata.description.contains("complexity_metrics"));
        assert!(metadata.description.contains("quality_trends"));
        assert!(metadata.description.contains("quality_history"));
        // Disambiguation: must clarify this is NOT for content/keyword search
        assert!(
            metadata
                .description
                .contains("NOT for searching code by content"),
            "graph description must explicitly disclaim content search"
        );
        assert_eq!(metadata.category, ToolCategory::Graph);
        assert!(!metadata.annotations.read_only);
        assert!(!metadata.annotations.destructive);
        assert!(metadata.annotations.requires_confirmation);
    }
}

// ============================================================================
// Schema Tests
// ============================================================================

mod schema_tests {
    use super::{create_mock_client, ToolHandler};
    use super::{GraphDependenciesTool, GraphImpactTool, GraphRelatedTool, GraphTool};

    #[test]
    fn test_graph_related_schema() {
        let client = create_mock_client();
        let tool = GraphRelatedTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("node_id"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("max_depth"));
        assert!(props.contains_key("relation_types"));

        // node_id should be required
        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            assert!(required.iter().any(|v| v.as_str() == Some("node_id")));
        }
    }

    #[test]
    fn test_graph_dependencies_schema() {
        let client = create_mock_client();
        let tool = GraphDependenciesTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("target_type"));
        assert!(props.contains_key("target_id"));
        assert!(props.contains_key("max_depth"));
        assert!(props.contains_key("include_transitive"));
    }

    #[test]
    fn test_graph_impact_schema() {
        let client = create_mock_client();
        let tool = GraphImpactTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("target_id"));
        assert!(props.contains_key("target_type"));
        assert!(props.contains_key("element_name"));
        assert!(props.contains_key("change_type"));
    }

    #[test]
    fn test_unified_graph_schema() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("action"));

        // Check action enum contains all expected actions
        if let Some(action) = props.get("action") {
            if let Some(enum_vals) = action.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"related"));
                assert!(values.contains(&"dependencies"));
                assert!(values.contains(&"impact"));
                assert!(values.contains(&"ingest"));
                assert!(values.contains(&"outbox_status"));
                assert!(values.contains(&"outbox_canary"));
                assert!(values.contains(&"call_path"));
                assert!(values.contains(&"path"));
                assert!(values.contains(&"circular_dependencies"));
                assert!(values.contains(&"unused_code"));
                assert!(values.contains(&"complexity_metrics"));
                assert!(values.contains(&"quality_trends"));
                assert!(values.contains(&"quality_history"));
                assert!(values.contains(&"quality_freshness"));
                assert!(values.contains(&"quality_snapshot"));
                assert!(values.contains(&"contradictions"));
                assert!(values.contains(&"decisions"));
            }
        }

        // Check call_path fields
        assert!(props.contains_key("source_type"));
        assert!(props.contains_key("source_id"));
        assert!(props.contains_key("target_type"));
        assert!(props.contains_key("target_id"));

        // Check path fields
        assert!(props.contains_key("source_node_id"));
        assert!(props.contains_key("target_node_id"));

        // Check other fields
        assert!(props.contains_key("wait"));
        assert!(props.contains_key("requested_tier"));
        assert!(props.contains_key("idempotency_scope"));
        assert!(props.contains_key("node_id"));
        assert!(props.contains_key("offset"));
        assert!(props.contains_key("element_type"));
        assert!(props.contains_key("start_date"));
        assert!(props.contains_key("end_date"));
    }
}

mod usages_target_type_tests {
    use super::{normalize_graph_target_type, normalize_usages_target_type};

    #[test]
    fn infers_pascal_case_targets_as_types() {
        assert_eq!(
            normalize_usages_target_type(None, "HydrationStateService"),
            "type"
        );
    }

    #[test]
    fn an_untyped_target_is_a_module_when_it_is_a_path_and_any_kind_otherwise() {
        // #468: the "component" default matched no Python function or module.
        for (id, expected) in [
            ("used_fn", "any"),
            ("util.py::used_fn", "any"),
            ("util.py", "module"),
            ("src/app", "module"),
            ("HydrationStateService", "type"),
        ] {
            assert_eq!(normalize_usages_target_type(None, id), expected, "{id}");
        }
    }

    #[test]
    fn normalizes_service_alias_to_type() {
        assert_eq!(
            normalize_usages_target_type(Some("service".to_string()), "HydrationStateService"),
            "type"
        );
    }

    #[test]
    fn impact_infers_pascal_case_targets_as_types() {
        assert_eq!(
            normalize_graph_target_type(None, "TaskService"),
            Some("type".to_string())
        );
    }

    #[test]
    fn impact_normalizes_service_alias_to_type() {
        assert_eq!(
            normalize_graph_target_type(Some("service".to_string()), "TaskService"),
            Some("type".to_string())
        );
    }
}

// ============================================================================
// Input Validation Tests
// ============================================================================

mod validation_tests {
    use super::{create_mock_client, json, ToolHandler};
    use super::{GraphDependenciesTool, GraphImpactTool, GraphRelatedTool, GraphTool};

    #[tokio::test]
    async fn test_graph_related_requires_node_id() {
        let client = create_mock_client();
        let tool = GraphRelatedTool::new(client);

        let result = tool
            .execute(json!({
                "node_id": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("node_id") || err.to_string().contains("UUID"));
    }

    #[tokio::test]
    async fn test_graph_related_invalid_uuid() {
        let client = create_mock_client();
        let tool = GraphRelatedTool::new(client);

        let result = tool
            .execute(json!({
                "node_id": "not-a-valid-uuid"
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_graph_dependencies_requires_target_id() {
        let client = create_mock_client();
        let tool = GraphDependenciesTool::new(client);

        let result = tool
            .execute(json!({
                "target_type": "function",
                "target_id": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_graph_impact_requires_target_id() {
        let client = create_mock_client();
        let tool = GraphImpactTool::new(client);

        let result = tool
            .execute(json!({
                "target_id": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_graph_tool_unknown_action() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "unknown_action"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Unknown action"));
        for action in [
            "hotspots",
            "pr_brief",
            "health_digest",
            "code_drift",
            "cross_project",
            "resolve_contradiction",
            "resolve_drift",
        ] {
            assert!(
                err.contains(action),
                "unknown action error should advertise `{action}`: {err}"
            );
        }
    }

    #[test]
    fn test_graph_tool_metadata_advertises_wave3_to_10_actions() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);
        let desc = &tool.metadata().description;
        for action in [
            "graph_read",
            "hotspots",
            "pr_brief",
            "health_digest",
            "code_drift",
            "contradictions",
            "cross_project",
            "lineage",
            "meeting_brief",
            "universal_impact",
            "entity_search",
            "resolve_contradiction",
            "resolve_drift",
        ] {
            assert!(
                desc.contains(action),
                "GraphTool description should advertise `{action}`: {desc}"
            );
        }
    }

    #[tokio::test]
    async fn test_graph_tool_related_requires_node_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "related"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("node_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_dependencies_requires_target_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "dependencies"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("target_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_impact_requires_target_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "impact"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("target_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_call_path_requires_fields() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // Missing source_type
        let result = tool
            .execute(json!({
                "action": "call_path",
                "source_id": "main"
            }))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("source_type"));

        // Missing source_id
        let result = tool
            .execute(json!({
                "action": "call_path",
                "source_type": "function"
            }))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("source_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_path_requires_fields() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // Missing source_node_id
        let result = tool
            .execute(json!({
                "action": "path",
                "target_node_id": "550e8400-e29b-41d4-a716-446655440000"
            }))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("source_node_id"));

        // Missing target_node_id
        let result = tool
            .execute(json!({
                "action": "path",
                "source_node_id": "550e8400-e29b-41d4-a716-446655440000"
            }))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("target_node_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_path_validates_uuids() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // Invalid source_node_id
        let result = tool
            .execute(json!({
                "action": "path",
                "source_node_id": "invalid-uuid",
                "target_node_id": "550e8400-e29b-41d4-a716-446655440000"
            }))
            .await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid source_node_id"));

        // Invalid target_node_id
        let result = tool
            .execute(json!({
                "action": "path",
                "source_node_id": "550e8400-e29b-41d4-a716-446655440000",
                "target_node_id": "invalid"
            }))
            .await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid target_node_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_deps_alias() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // "deps" should work as alias for "dependencies"
        let result = tool
            .execute(json!({
                "action": "deps"
            }))
            .await;

        assert!(result.is_err());
        // Should fail because target_id is missing, not because action is invalid
        assert!(result.unwrap_err().to_string().contains("target_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_decisions_requires_node_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // decisions action requires node_id
        let result = tool
            .execute(json!({
                "action": "decisions"
            }))
            .await;

        // Should fail because node_id is required
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("node_id"));
    }

    #[tokio::test]
    async fn test_graph_tool_circular_dependencies_requires_project_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // circular_dependencies now requires project_id
        let result = tool
            .execute(json!({
                "action": "circular_dependencies"
            }))
            .await;

        // Should fail (either validation or network error)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should not be an unknown action error
        assert!(!err.contains("Unknown action"));
    }

    #[tokio::test]
    async fn test_graph_tool_unused_code_requires_project_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // unused_code now requires project_id
        let result = tool
            .execute(json!({
                "action": "unused_code"
            }))
            .await;

        // Should fail (either validation or network error)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should not be an unknown action error
        assert!(!err.contains("Unknown action"));
    }

    #[tokio::test]
    async fn test_graph_tool_ingest_requires_project_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // ingest now requires project_id
        let result = tool
            .execute(json!({
                "action": "ingest"
            }))
            .await;

        // Should fail (either validation or network error)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should not be an unknown action error
        assert!(!err.contains("Unknown action"));
    }

    #[tokio::test]
    async fn test_graph_tool_outbox_status_requires_project_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "outbox_status"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(!err.contains("Unknown action"));
    }

    #[tokio::test]
    async fn test_graph_tool_outbox_canary_requires_project_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        let result = tool
            .execute(json!({
                "action": "outbox_canary"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(!err.contains("Unknown action"));
    }

    #[tokio::test]
    async fn test_graph_tool_contradictions_accepts_optional_node_id() {
        let client = create_mock_client();
        let tool = GraphTool::new(client);

        // contradictions treats node_id as optional — passing None scopes
        // to workspace-level contradiction detection.
        let result = tool
            .execute(json!({
                "action": "contradictions"
            }))
            .await;

        // Should not fail on missing node_id (it's optional).
        // It may fail for other reasons (mock client, no workspace) but
        // the error should NOT be about a missing node_id.
        if let Err(err) = &result {
            let msg = err.to_string();
            assert!(
                !msg.contains("node_id is required"),
                "contradictions should accept optional node_id, got: {}",
                msg
            );
        }
    }
}

// ============================================================================
// Input Struct Tests
// ============================================================================

mod input_struct_tests {
    use super::json;
    use super::{GraphDependenciesInput, GraphImpactInput, GraphInput, GraphRelatedInput};

    #[test]
    fn test_graph_related_input_deserialization() {
        let input: GraphRelatedInput = serde_json::from_value(json!({
            "node_id": "550e8400-e29b-41d4-a716-446655440000",
            "workspace_id": "550e8400-e29b-41d4-a716-446655440001",
            "max_depth": 3,
            "relation_types": ["depends_on", "calls"]
        }))
        .unwrap();

        assert_eq!(input.node_id, "550e8400-e29b-41d4-a716-446655440000");
        assert!(input.workspace_id.is_some());
        assert_eq!(input.max_depth, Some(3));
        assert_eq!(
            input.relation_types,
            Some(vec!["depends_on".to_string(), "calls".to_string()])
        );
    }

    #[test]
    fn test_graph_dependencies_input_deserialization() {
        let input: GraphDependenciesInput = serde_json::from_value(json!({
            "target_type": "module",
            "target_id": "src/utils/helpers.ts",
            "max_depth": 2
        }))
        .unwrap();

        assert_eq!(input.target_type, "module");
        assert_eq!(input.target_id, "src/utils/helpers.ts");
        assert_eq!(input.max_depth, Some(2));
    }

    #[test]
    fn test_graph_impact_input_deserialization() {
        let input: GraphImpactInput = serde_json::from_value(json!({
            "target_id": "types/index.ts",
            "element_name": "UserType",
            "change_type": "modify_signature"
        }))
        .unwrap();

        assert_eq!(input.target_id, "types/index.ts");
        assert_eq!(input.element_name, Some("UserType".to_string()));
        assert_eq!(input.change_type, Some("modify_signature".to_string()));
    }

    #[test]
    fn test_graph_input_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "call_path",
            "source_type": "function",
            "source_id": "handleLogin",
            "target_type": "function",
            "target_id": "validateToken"
        }))
        .unwrap();

        assert_eq!(input.action, "call_path");
        assert_eq!(input.source_type, Some("function".to_string()));
        assert_eq!(input.source_id, Some("handleLogin".to_string()));
        assert_eq!(input.target_type, Some("function".to_string()));
        assert_eq!(input.target_id, Some("validateToken".to_string()));
    }

    #[test]
    fn test_graph_input_path_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "path",
            "source_node_id": "550e8400-e29b-41d4-a716-446655440000",
            "target_node_id": "550e8400-e29b-41d4-a716-446655440001"
        }))
        .unwrap();

        assert_eq!(input.action, "path");
        assert!(input.source_node_id.is_some());
        assert!(input.target_node_id.is_some());
    }

    #[test]
    fn test_graph_input_ingest_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "ingest",
            "wait": true
        }))
        .unwrap();

        assert_eq!(input.action, "ingest");
        assert_eq!(input.wait, Some(true));
    }

    #[test]
    fn test_graph_input_outbox_canary_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "outbox_canary",
            "requested_tier": "full",
            "idempotency_scope": "manual-smoke"
        }))
        .unwrap();

        assert_eq!(input.action, "outbox_canary");
        assert_eq!(input.requested_tier, Some("full".to_string()));
        assert_eq!(input.idempotency_scope, Some("manual-smoke".to_string()));
    }

    #[test]
    fn test_graph_input_contradictions_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "contradictions",
            "node_id": "550e8400-e29b-41d4-a716-446655440000",
            "limit": 10
        }))
        .unwrap();

        assert_eq!(input.action, "contradictions");
        assert!(input.node_id.is_some());
        assert_eq!(input.limit, Some(10));
    }

    #[test]
    fn test_graph_input_quality_fields_deserialization() {
        let input: GraphInput = serde_json::from_value(json!({
            "action": "quality_trends",
            "limit": 30,
            "offset": 10,
            "element_type": "Function",
            "start_date": "2026-05-01",
            "end_date": "2026-05-14"
        }))
        .unwrap();

        assert_eq!(input.action, "quality_trends");
        assert_eq!(input.limit, Some(30));
        assert_eq!(input.offset, Some(10));
        assert_eq!(input.element_type, Some("Function".to_string()));
        assert_eq!(input.start_date, Some("2026-05-01".to_string()));
        assert_eq!(input.end_date, Some("2026-05-14".to_string()));
    }
}

// ============================================================================
// Tool Registration Tests
// ============================================================================

mod registration_tests {
    #[test]
    fn test_graph_tool_count() {
        // Expected graph tools:
        // - graph (unified)
        // - graph_related
        // - graph_dependencies
        // - graph_impact
        // Total: 4 tools

        let expected_tools = [
            "graph",
            "graph_related",
            "graph_dependencies",
            "graph_impact",
        ];

        assert_eq!(expected_tools.len(), 4);
    }

    #[test]
    fn test_graph_actions_coverage() {
        // Document all graph actions in the unified tool:
        // Query-requiring actions:
        // - related: Find related code (requires query)
        // - dependencies/deps: Module dependencies (requires query)
        // - impact: Change impact analysis (requires query)
        //
        // Call path action:
        // - call_path: Function call path (requires source_type + source_id)
        //
        // Path action:
        // - path: Path between nodes (requires source_node_id + target_node_id)
        //
        // No-required-params actions:
        // - ingest: Build/rebuild graph
        // - outbox_status: Inspect relationship storage graph outbox
        // - outbox_canary: Enqueue relationship storage graph outbox canary
        // - circular_dependencies: Find circular deps
        // - unused_code: Find unused code
        // - complexity_metrics: Retrieve dashboard complexity data
        // - quality_trends: Retrieve Code Health trend data
        // - quality_history: Retrieve saved Code Health scan history
        // - quality_freshness: Inspect dashboard-quality cache freshness
        // - quality_snapshot: Record a Code Health trend/history snapshot
        // - contradictions: Find contradictions (optional node_id)
        // - decisions: Decision history (optional query)

        let all_actions = [
            "related",
            "dependencies",
            "impact",
            "call_path",
            "path",
            "ingest",
            "outbox_status",
            "outbox_canary",
            "circular_dependencies",
            "unused_code",
            "complexity_metrics",
            "quality_trends",
            "quality_history",
            "quality_freshness",
            "quality_snapshot",
            "contradictions",
            "decisions",
        ];

        assert_eq!(all_actions.len(), 17);
    }
}

// ============================================================================
// Call Path Compatibility Tests
// ============================================================================

mod call_path_compat_tests {
    use super::{call_path_node_count, json, normalize_call_path_result};

    #[test]
    fn test_call_path_node_count_legacy_path() {
        let result = json!({
            "path": ["find_dependencies", "find_module_dependencies"]
        });

        assert_eq!(call_path_node_count(&result), 2);
    }

    #[test]
    fn test_call_path_node_count_modern_paths_functions() {
        let result = json!({
            "paths": [
                {
                    "functions": ["find_dependencies", "find_module_dependencies"],
                    "length": 1
                }
            ],
            "shortest_path_length": 1,
            "total_paths_found": 1
        });

        assert_eq!(call_path_node_count(&result), 2);
    }

    #[test]
    fn test_call_path_node_count_modern_paths_length_only() {
        let result = json!({
            "paths": [
                {
                    "length": 3
                }
            ]
        });

        assert_eq!(call_path_node_count(&result), 4);
    }

    #[test]
    fn test_normalize_call_path_result_injects_legacy_path() {
        let result = json!({
            "paths": [
                {
                    "functions": ["a", "b", "c"],
                    "length": 2
                }
            ],
            "shortest_path_length": 2,
            "total_paths_found": 1
        });

        let normalized = normalize_call_path_result(result);
        assert_eq!(normalized["path"], json!(["a", "b", "c"]));
    }

    #[test]
    fn test_normalize_call_path_result_preserves_existing_path() {
        let result = json!({
            "path": ["legacy_a", "legacy_b"],
            "paths": [
                {
                    "functions": ["modern_a", "modern_b"],
                    "length": 1
                }
            ]
        });

        let normalized = normalize_call_path_result(result);
        assert_eq!(normalized["path"], json!(["legacy_a", "legacy_b"]));
    }
}

// ============================================================================
// Call Path Text Rendering Tests
// ============================================================================

mod call_path_render_tests {
    use super::{json, render_call_paths};

    #[test]
    fn renders_http_and_event_hops_and_counts_service_crossings() {
        let result = json!({
            "paths": [
                {
                    "functions": ["Purchase", "Complete", "GrantItems", "Grant", "GrantInventory"],
                    "length": 4,
                    "hops": [
                        {"kind": "call"},
                        {"kind": "call"},
                        {"kind": "http", "via": "POST /inventory/grant"},
                        {"kind": "call"}
                    ]
                },
                {
                    "functions": ["Purchase", "Publish", "OnPurchased", "GrantInventory"],
                    "length": 3,
                    "hops": [
                        {"kind": "indirect"},
                        {"kind": "event", "via": "purchase.completed"},
                        {"kind": "call"}
                    ]
                }
            ],
            "path": ["Purchase", "Complete", "GrantItems", "Grant", "GrantInventory"],
            "shortest_path_length": 3,
            "total_paths_found": 2
        });

        let text = render_call_paths(&result, "Purchase", Some("GrantInventory"), None);
        assert_eq!(
            text,
            "1. Purchase -> Complete -> GrantItems =http POST /inventory/grant=> Grant -> GrantInventory (4 steps)\n\
             2. Purchase -(registers)-> Publish =event purchase.completed=> OnPurchased -> GrantInventory (3 steps)\n\
             Crosses services: 1 HTTP hop(s), 1 event hop(s)."
        );
    }

    #[test]
    fn joins_with_calls_when_hops_are_missing() {
        let result = json!({
            "paths": [{"functions": ["a", "b", "c"], "length": 2}],
            "path": ["a", "b", "c"],
            "shortest_path_length": 2,
            "total_paths_found": 1
        });

        let text = render_call_paths(&result, "a", Some("c"), Some(3));
        assert_eq!(text, "1. a -> b -> c (2 steps)");
    }

    #[test]
    fn joins_with_calls_when_hops_do_not_line_up() {
        let result = json!({
            "paths": [{
                "functions": ["a", "b", "c"],
                "length": 2,
                "hops": [{"kind": "http", "via": "GET /b"}]
            }]
        });

        let text = render_call_paths(&result, "a", Some("c"), None);
        assert_eq!(text, "1. a -> b -> c (2 steps)");
        assert!(!text.contains("Crosses services"));
    }

    #[test]
    fn says_no_path_was_found_with_the_request_and_default_depth() {
        let result = json!({
            "paths": [],
            "path": [],
            "shortest_path_length": 0,
            "total_paths_found": 0
        });

        assert_eq!(
            render_call_paths(&result, "Purchase", Some("GrantInventory"), None),
            "No call path found from Purchase to GrantInventory within depth 5."
        );
        assert_eq!(
            render_call_paths(&result, "Purchase", Some("GrantInventory"), Some(8)),
            "No call path found from Purchase to GrantInventory within depth 8."
        );
    }

    #[test]
    fn caps_the_listing_at_five_paths_and_counts_shared_crossings_once() {
        let paths = (0..7)
            .map(|index| {
                json!({
                    "functions": ["Checkout", format!("Step{}", index), "Charge", "Settle"],
                    "length": 3,
                    "hops": [
                        {"kind": "call"},
                        {"kind": "call"},
                        {"kind": "http", "via": "POST /payments/settle"}
                    ]
                })
            })
            .collect::<Vec<_>>();
        let result = json!({"paths": paths, "total_paths_found": 7});

        let text = render_call_paths(&result, "Checkout", Some("Settle"), None);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 7);
        assert_eq!(
            lines[0],
            "1. Checkout -> Step0 -> Charge =http POST /payments/settle=> Settle (3 steps)"
        );
        assert!(lines[4].starts_with("5. Checkout -> Step4 "));
        assert_eq!(lines[5], "...and 2 more paths in the structured result.");
        assert_eq!(lines[6], "Crosses services: 1 HTTP hop(s), 0 event hop(s).");
    }

    #[test]
    fn renders_the_legacy_path_when_paths_are_absent() {
        let result = json!({"path": ["find_dependencies", "find_module_dependencies"]});

        assert_eq!(
            render_call_paths(&result, "find_dependencies", None, None),
            "1. find_dependencies -> find_module_dependencies (1 step)"
        );
    }
}

// ============================================================================
// Knowledge that refers to code
// ============================================================================

#[test]
fn code_knowledge_text_groups_by_type_and_says_how_each_refers() {
    let result = json!({
        "target": {"id": "services/inventory/store.go::Store.GrantInventory"},
        "knowledge": [
            {"node": {"id": "d1", "node_type": "decision", "summary": "Grants are idempotent per receipt"}, "reason": "code_ref"},
            {"node": {"id": "l1", "node_type": "lesson", "summary": "Retry storms double-granted items"}, "reason": "mentions_path"},
            {"node": {"id": "d2", "node_type": "decision", "summary": "Store.GrantInventory must stay idempotent"}, "reason": "mentions_symbol"}
        ],
        "events": [{"event_type": "task", "title": "Make grants idempotent", "reason": "code_ref"}],
        "docs": [{"title": "Inventory runbook", "reason": "mentions_path"}]
    });
    assert_eq!(
        render_code_knowledge(&result),
        "Knowledge that refers to services/inventory/store.go::Store.GrantInventory:\n\
         Decisions (2):\n\
         1. Grants are idempotent per receipt (records a reference to it; d1)\n\
         2. Store.GrantInventory must stay idempotent (names it; d2)\n\
         Lessons (1):\n\
         1. Retry storms double-granted items (names its file; l1)\n\
         Tasks and notes (1):\n\
         1. [task] Make grants idempotent (records a reference to it)\n\
         Docs (1):\n\
         1. Inventory runbook (names its file)"
    );
}

#[test]
fn code_knowledge_text_says_when_nothing_refers_to_the_code() {
    let result = json!({"target": {"id": "src/x.rs"}, "knowledge": [], "events": [], "docs": []});
    assert_eq!(
        render_code_knowledge(&result),
        "No decisions, lessons, tasks or docs refer to src/x.rs yet."
    );
}

#[test]
fn related_decisions_text_lists_each_decision() {
    let result = json!([
        {"id": "d1", "summary": "Use Postgres for the graph"},
        {"id": "d2", "summary": "Keep the old store for parity checks"}
    ]);
    assert_eq!(
        render_related_decisions(&result),
        "Related decisions (2):\n1. Use Postgres for the graph (d1)\n2. Keep the old store for parity checks (d2)"
    );
    assert_eq!(
        render_related_decisions(&json!([])),
        "No decisions are related to this node."
    );
}

#[test]
fn neighborhood_text_lists_items_by_distance_with_their_links() {
    let result = json!({
        "center": {"kind": "event", "subtype": "plan", "title": "Make grants idempotent", "id": "p"},
        "neighbors": [
            {"item": {"kind": "knowledge", "subtype": "decision", "title": "Grants are idempotent per receipt", "id": "d"},
             "depth": 1, "relation": "links", "direction": "out"},
            {"item": {"kind": "event", "subtype": "task", "title": "Add the receipt key", "id": "t"},
             "depth": 1, "relation": "part_of", "direction": "in"},
            {"item": {"kind": "code", "title": "services/inventory/store.go::Store.GrantInventory", "id": "services/inventory/store.go::Store.GrantInventory"},
             "depth": 2, "relation": "about", "direction": "out"}
        ]
    });
    assert_eq!(
        render_neighborhood(&result),
        "Linked to [plan] Make grants idempotent:\n\
         Directly (2):\n\
         1. [decision] Grants are idempotent per receipt (-> links; d)\n\
         2. [task] Add the receipt key (<- part_of; t)\n\
         2 links away (1):\n\
         1. [code] services/inventory/store.go::Store.GrantInventory (-> about; services/inventory/store.go::Store.GrantInventory)"
    );
    assert_eq!(
        render_neighborhood(
            &json!({"center": {"kind": "doc", "title": "Runbook"}, "neighbors": []})
        ),
        "Nothing is linked to [doc] Runbook."
    );
}

#[test]
fn item_path_text_follows_each_link_in_the_direction_it_was_walked() {
    let result = json!({
        "items": [
            {"id": "d", "kind": "knowledge", "subtype": "decision", "title": "Grants are idempotent"},
            {"id": "p", "kind": "event", "subtype": "plan", "title": "Make grants idempotent"},
            {"id": "h", "kind": "handoff", "title": "Hand over grants"},
            {"id": "b", "kind": "ticket", "subtype": "bug", "title": "Double grants"}
        ],
        "links": [
            {"from": {"kind": "event", "id": "p"}, "to": {"kind": "knowledge", "id": "d"}, "relation": "links"},
            {"from": {"kind": "handoff", "id": "h"}, "to": {"kind": "event", "id": "p"}, "relation": "links"},
            {"from": {"kind": "handoff", "id": "h"}, "to": {"kind": "ticket", "id": "b"}, "relation": "links"}
        ]
    });
    assert_eq!(
        render_item_path(&result),
        "Path (3 links):\n\
         [decision] Grants are idempotent\n  \
         <- links [plan] Make grants idempotent\n  \
         <- links [handoff] Hand over grants\n  \
         -> links [bug] Double grants"
    );
    assert_eq!(
        render_item_path(&Value::Null),
        "No path links these items within reach."
    );
}

#[test]
fn graph_tool_schema_exposes_pr_brief_and_changed_files() {
    let tool = GraphTool::new(create_mock_client());
    let schema = tool.input_schema();
    let actions = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");
    assert!(
        actions.iter().any(|v| v.as_str() == Some("pr_brief")),
        "expected pr_brief in graph action enum"
    );
    assert!(
        actions.iter().any(|v| v.as_str() == Some("hotspots")),
        "expected hotspots in graph action enum"
    );
    assert!(
        schema["properties"]["changed_files"].is_object(),
        "expected changed_files property in graph schema"
    );
    assert!(
        schema["properties"]["pull_number"].is_object(),
        "expected pull_number property in graph schema"
    );
}

#[test]
fn format_impact_analysis_renders_wave8_enrichment_fields() {
    let payload = json!({
        "directly_affected": 4,
        "affected_modules": ["src/checkout.rs"],
        "affected_functions": ["charge_card"],
        "risk_level": "High",
        "hotspot_risk_score": 76.4,
        "hotspot_risk_tier": "critical",
        "open_code_drift": [
            {"line": 42, "old_value": "LEGACY_URL", "new_value": "PRIMARY_URL", "kind": "env_var"}
        ],
        "co_change_peers": [
            {"file_path": "src/refund.rs", "co_change_count": 7}
        ],
        "owners": ["@payments-team", "alice"],
        "covering_tests": ["tests/billing_test.rs"],
        "cross_service_edges": [
            {"direction": "out", "call_type": "event", "via": "order.paid", "peer_name": "notify"}
        ],
        "linked_knowledge": [
            {"node_type": "decision", "summary": "Always pass idempotency key"}
        ]
    });
    let text = format_impact_analysis_text("src/charge.rs", &payload);
    assert!(text.contains("Hotspot risk: critical (76/100)"));
    assert!(text.contains("L42: retired `LEGACY_URL` -> `PRIMARY_URL`"));
    assert!(text.contains("- src/refund.rs (7x)"));
    assert!(text.contains("Owners (OWNED_BY): @payments-team, alice"));
    assert!(text.contains("Covering tests (TESTED_BY): tests/billing_test.rs"));
    assert!(text.contains("out event:order.paid -> notify"));
    assert!(text.contains("[decision] Always pass idempotency key"));
}

#[test]
fn format_health_digest_renders_priority_contradictions() {
    let payload = json!({
        "headline": "2 active knowledge contradictions need review.",
        "highlights": ["2 active knowledge contradictions awaiting triage."],
        "active_contradictions": {
            "open_count": 2,
            "high_priority_count": 1,
            "top_pairs": [
                {
                    "relation_id": "rel-1",
                    "node_a": {"node_type": "decision", "summary": "Use Redis pubsub"},
                    "node_b": {"node_type": "decision", "summary": "Use Postgres LISTEN/NOTIFY"}
                }
            ]
        }
    });
    let text = format_health_digest_text(&payload);
    assert!(text.contains("Active contradictions (2 open, 1 decision/constraint/lesson priority):"));
    assert!(text.contains("[decision vs decision] \"Use Redis pubsub\" vs \"Use Postgres LISTEN/NOTIFY\" (relation_id=rel-1)"));
}

#[test]
fn format_contradictions_renders_workspace_pairs_and_resolution_hint() {
    let payload = json!({
        "open_count": 3,
        "high_priority_count": 2,
        "contradictions": [
            {
                "relation_id": "rel-abc",
                "strength": 0.91,
                "is_high_priority": true,
                "node_a_type": "decision",
                "node_a_summary": "Keep the current index for code search",
                "node_b_type": "decision",
                "node_b_summary": "Migrate code search to PG18"
            }
        ]
    });
    let text = format_contradictions_text(&payload);
    assert!(text.contains(
        "Active knowledge contradictions: 3 open (2 decision/constraint/lesson priority)"
    ));
    assert!(text.contains("[HIGH] [decision vs decision] \"Keep the current index for code search\" vs \"Migrate code search to PG18\" (relation_id=rel-abc, strength=0.91)"));
    assert!(text.contains("graph(action=\"resolve_contradiction\""));
}

#[test]
fn format_code_drift_renders_file_locations_and_replacements() {
    let payload = json!({
        "count": 1,
        "total_count": 12,
        "findings": [
            {
                "id": "drift-1",
                "file_path": "src/config.rs",
                "line": 88,
                "kind": "env_var",
                "old_value": "LEGACY_BROKER_URL",
                "new_value": "PRIMARY_BROKER_URL",
                "confidence": 0.92,
                "knowledge_summary": "Retire legacy broker URL"
            }
        ]
    });
    let text = format_code_drift_text(&payload);
    assert!(text.contains("Found 12 open stale code reference(s) to retired knowledge (showing 1)"));
    assert!(text.contains("[env_var] `src/config.rs:88`: retired `LEGACY_BROKER_URL` -> `PRIMARY_BROKER_URL` (conf 92%) [id=drift-1] — Retire legacy broker URL"));
    assert!(text.contains("graph(action=\"resolve_drift\""));
}

#[test]
fn format_resolve_drift_summarizes_status_and_location() {
    let payload = json!({
        "finding_id": "drift-1",
        "status": "dismissed",
        "file_path": "src/render.rs",
        "line": 1,
        "old_value": "Render"
    });
    assert_eq!(
        format_resolve_drift_text(&payload),
        "Marked code drift finding drift-1 as dismissed (`Render` at `src/render.rs:1`)."
    );
}

#[test]
fn format_resolve_contradiction_summarizes_supersede_and_dismiss() {
    let sup = json!({
        "relation_id": "rel-1",
        "action": "supersede_older",
        "superseded_node_id": "node-old",
        "retained_node_id": "node-new",
        "stamped_event_count": 2,
        "drift_scan_triggered": true
    });
    let text = format_resolve_contradiction_text(&sup);
    assert!(text.contains("Resolved contradiction rel-1 (supersede_older): superseded node-old, retained node-new, stamped 2 source event(s). Incremental code-drift scan queued."));
    let dismiss = json!({"relation_id": "rel-2", "action": "dismiss"});
    assert_eq!(
        format_resolve_contradiction_text(&dismiss),
        "Dismissed contradiction relation rel-2."
    );
}

// ============================================================================
// resolve_drift: the status it records (ticket 71d7a561)
// ============================================================================

/// `graph(action="resolve_drift")` run through `GraphTool::execute` against a
/// local API that records what reached it. The tool description names the
/// action's values as `resolve|dismiss` (the `resolution` parameter), the
/// project rules name them as `status="resolved|dismissed"`; both must record
/// what the caller asked for, and nothing else.
mod resolve_drift_status_tests {
    use super::{json, GraphTool, TestFixtures, ToolHandler};
    use crate::testing::within_real_time;
    use mcp_client::ContextStreamClient;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
    const FINDING: &str = "22222222-2222-4222-8222-222222222222";
    const RESOLVE_ROUTE: &str = "/graph/code-drift/resolve";

    /// Runs one `resolve_drift` call with `extra` merged into the arguments.
    /// Returns the tool's answer (its text, or the refusal) and the bodies of
    /// the requests that reached the resolve route.
    async fn resolve_drift(extra: Value) -> (Result<String, String>, Vec<Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind resolve_drift listener");
        let addr = listener.local_addr().expect("listener addr");
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let (head, body) = loop {
                        let mut chunk = [0u8; 4096];
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let len: usize = head
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break (head, buf[end + 4..end + 4 + len].to_vec());
                        }
                    };
                    let request_line = head.lines().next().unwrap_or_default();
                    let reply = if request_line.starts_with("POST ")
                        && request_line.contains(RESOLVE_ROUTE)
                    {
                        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let status = body["status"].clone();
                        recorded.lock().unwrap().push(body);
                        json!({"finding_id": FINDING, "status": status})
                    } else {
                        json!({})
                    }
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{addr}");
        config.api_key = Some("test-key".to_string());
        // Scope comes from the call's workspace_id alone, not a fixture default.
        config.default_workspace_id = None;
        config.default_project_id = None;
        let tool = GraphTool::new(ContextStreamClient::new(config));
        let mut args = json!({
            "action": "resolve_drift",
            "finding_id": FINDING,
            "workspace_id": WORKSPACE,
        });
        for (key, value) in extra.as_object().expect("extra arguments").clone() {
            args[key] = value;
        }
        let outcome = within_real_time(
            Duration::from_secs(60),
            "graph resolve_drift",
            tool.execute(args),
        )
        .await;
        server.abort();
        let answer = outcome
            .map(|result| {
                result
                    .content
                    .iter()
                    .filter_map(|item| match item {
                        mcp_types::tool::ContentItem::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .map_err(|err| err.to_string());
        let bodies = seen.lock().unwrap().clone();
        (answer, bodies)
    }

    async fn records(extra: Value, expected: &str) {
        let (answer, bodies) = resolve_drift(extra.clone()).await;
        let text = answer.unwrap_or_else(|err| panic!("{extra} was refused: {err}"));
        assert_eq!(
            bodies.len(),
            1,
            "{extra}: one resolve request expected, got {bodies:?}"
        );
        assert_eq!(
            bodies[0]["status"], expected,
            "{extra} must record the finding as {expected}; the API was sent {}",
            bodies[0]
        );
        assert_eq!(bodies[0]["finding_id"], FINDING);
        assert!(text.contains(&format!("as {expected}")), "{extra}: {text}");
    }

    async fn refused(extra: Value) -> String {
        let (answer, bodies) = resolve_drift(extra.clone()).await;
        assert!(
            bodies.is_empty(),
            "{extra} must not reach the API; it sent {bodies:?} (answer: {answer:?})"
        );
        answer.expect_err(&format!("{extra} must be refused"))
    }

    #[tokio::test]
    async fn resolution_resolve_records_resolved() {
        records(json!({"resolution": "resolve"}), "resolved").await;
    }

    #[tokio::test]
    async fn resolution_dismiss_records_dismissed() {
        records(json!({"resolution": "dismiss"}), "dismissed").await;
    }

    #[tokio::test]
    async fn status_resolved_and_dismissed_still_work() {
        records(json!({"status": "resolved"}), "resolved").await;
        records(json!({"status": "dismissed"}), "dismissed").await;
    }

    #[tokio::test]
    async fn agreeing_status_and_resolution_are_accepted() {
        records(
            json!({"status": "resolved", "resolution": "resolve"}),
            "resolved",
        )
        .await;
    }

    #[tokio::test]
    async fn an_unknown_resolution_is_refused_with_the_allowed_values() {
        let err = refused(json!({"resolution": "fixed"})).await;
        for allowed in ["resolve", "dismiss", "resolved", "dismissed"] {
            assert!(
                err.contains(allowed),
                "refusal must name `{allowed}`: {err}"
            );
        }
        assert!(err.contains("fixed"), "refusal must quote the value: {err}");
    }

    #[tokio::test]
    async fn an_unknown_status_is_refused_with_the_allowed_values() {
        let err = refused(json!({"status": "fixed"})).await;
        for allowed in ["resolve", "dismiss", "resolved", "dismissed"] {
            assert!(
                err.contains(allowed),
                "refusal must name `{allowed}`: {err}"
            );
        }
        assert!(err.contains("fixed"), "refusal must quote the value: {err}");
    }

    #[tokio::test]
    async fn conflicting_status_and_resolution_are_refused() {
        let err = refused(json!({"status": "dismissed", "resolution": "resolve"})).await;
        assert!(
            err.contains("dismissed") && err.contains("resolve"),
            "refusal must name both values: {err}"
        );
        refused(json!({"status": "resolved", "resolution": "dismiss"})).await;
    }

    #[tokio::test]
    async fn neither_status_nor_resolution_keeps_the_documented_dismissed_default() {
        // CHANGELOG (resolve_drift's first entry): "dismissed (the default,
        // for a false positive)". Callers may rely on it.
        records(json!({}), "dismissed").await;
        records(json!({"status": " ", "resolution": ""}), "dismissed").await;
    }

    #[test]
    fn the_schema_names_resolve_drift_values_on_status_and_resolution() {
        let tool = GraphTool::new(super::create_mock_client());
        let schema = tool.input_schema();
        let status = schema["properties"]["status"]["description"]
            .as_str()
            .unwrap_or_default();
        let resolution = schema["properties"]["resolution"]["description"]
            .as_str()
            .unwrap_or_default();
        for (param, description) in [("status", status), ("resolution", resolution)] {
            assert!(
                description.contains("resolve_drift"),
                "`{param}` must say what it means for resolve_drift: {description}"
            );
        }
        assert!(
            status.contains("resolved") && status.contains("dismissed"),
            "{status}"
        );
        assert!(
            resolution.contains("resolve") && resolution.contains("dismiss"),
            "{resolution}"
        );
    }

    /// The tool's definition as tools/list sends it, in o200k tokens: it is
    /// paid for in every session, so its growth is a decision. Printed with
    /// `--nocapture`.
    #[test]
    fn the_graph_tool_definition_stays_within_its_token_budget() {
        let tool = GraphTool::new(super::create_mock_client());
        let definition = json!({
            "name": tool.metadata().name,
            "description": tool.metadata().description,
            "inputSchema": tool.input_schema(),
        })
        .to_string();
        let tokens = tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&definition)
            .len();
        println!(
            "graph tool definition: {tokens} o200k tokens, {} bytes",
            definition.len()
        );
        assert!(tokens <= GRAPH_TOKEN_BUDGET, "{tokens} tokens");
    }

    /// 1,808 before ticket 71d7a561; 1,828 once `status` and `resolution`
    /// name their resolve_drift values and `status` its default; 1,859 with
    /// entity_upsert's `is_personal` (ticket 89a3964a).
    const GRAPH_TOKEN_BUDGET: usize = 1_860;
}

/// The callers (`usages`) action against an API that answers as the real
/// route does: at most `limit` rows (25 when none is sent, clamped to
/// 1..=100), and a `total_count` that is only the number of rows returned.
/// Each row carries the using element's id, file, name and node type, the
/// kind of edge, and the line where that element is defined (none for a
/// module).
mod usages_limit_tests {
    use super::{json, GraphTool, TestFixtures, ToolHandler};
    use crate::testing::within_real_time;
    use mcp_client::ContextStreamClient;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
    const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

    /// Asks the graph tool for the usages of a function with `callers`
    /// callers. Returns the answer's text, its structured content and the
    /// bodies of the usages requests.
    async fn usages(callers: usize, extra: Value) -> (String, Value, Vec<Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind usages listener");
        let addr = listener.local_addr().expect("listener addr");
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let (head, body) = loop {
                        let mut chunk = [0u8; 4096];
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let len: usize = head
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break (head, buf[end + 4..end + 4 + len].to_vec());
                        }
                    };
                    let request_line = head.lines().next().unwrap_or_default();
                    let reply = if request_line.contains("/graph/usages") {
                        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let limit = body["limit"].as_i64().unwrap_or(25).clamp(1, 100) as usize;
                        recorded.lock().unwrap().push(body);
                        let rows: Vec<Value> = (0..callers.min(limit))
                            .map(|n| match n {
                                // A module that calls it at top level: no line.
                                0 => json!({"id": "cmd/main.go", "file_path": "cmd/main.go",
                                            "name": "main.go", "usage_type": "CALLS",
                                            "node_type": "module"}),
                                // An edge that is no call.
                                1 => json!({"id": "pkg/types.go", "file_path": "pkg/types.go",
                                            "name": "types.go", "usage_type": "IMPORTS",
                                            "node_type": "module", "line_number": 1}),
                                _ => json!({"id": format!("pkg/c{n:03}.go::Use{n:03}"),
                                            "file_path": format!("pkg/c{n:03}.go"),
                                            "name": format!("Use{n:03}"), "usage_type": "CALLS",
                                            "node_type": "function", "line_number": 10 + n}),
                            })
                            .collect();
                        json!({"total_count": rows.len(), "usages": rows})
                    } else if request_line.contains(&format!("/projects/{PROJECT}")) {
                        json!({"id": PROJECT, "name": "p", "workspace_id": WORKSPACE})
                    } else {
                        json!({})
                    }
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{addr}");
        config.api_key = Some("test-key".to_string());
        let tool = GraphTool::new(ContextStreamClient::new(config));
        let mut args = json!({
            "action": "usages",
            "target_id": "ManyCallersFn",
            "target_type": "function",
            "workspace_id": WORKSPACE,
            "project_id": PROJECT,
        });
        for (key, value) in extra.as_object().expect("extra arguments").clone() {
            args[key] = value;
        }
        let outcome = within_real_time(Duration::from_secs(60), "graph usages", tool.execute(args))
            .await
            .expect("the usages answer");
        server.abort();
        let text = outcome
            .content
            .iter()
            .filter_map(|item| match item {
                mcp_types::tool::ContentItem::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let structured = outcome.structured_content.clone().unwrap_or(Value::Null);
        let bodies = seen.lock().unwrap().clone();
        (text, structured, bodies)
    }

    /// A function with 120 callers: the action asks for the API's maximum
    /// (100), gets 100, and says the list may be longer instead of calling
    /// 100 the count.
    #[tokio::test]
    async fn the_callers_action_asks_for_the_apis_maximum_and_says_when_the_page_is_full() {
        let (text, structured, bodies) = usages(120, json!({})).await;
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert_eq!(bodies[0]["limit"], 100, "{bodies:?}");
        assert_eq!(structured["usages"].as_array().map(Vec::len), Some(100));
        assert!(text.contains("at least 100"), "{text}");
        assert!(text.contains("may be longer"), "{text}");
    }

    /// A limit the caller gives is sent; a page that is not full is the
    /// whole list and its count says so plainly.
    #[tokio::test]
    async fn a_limit_given_is_sent_and_a_short_list_is_its_count() {
        let (text, _, bodies) = usages(30, json!({"limit": 50})).await;
        assert_eq!(bodies[0]["limit"], 50, "{bodies:?}");
        assert!(text.contains("Found 30 usages"), "{text}");
        assert!(!text.contains("may be longer"), "{text}");

        let (text, _, bodies) = usages(80, json!({"limit": 40})).await;
        assert_eq!(bodies[0]["limit"], 40, "{bodies:?}");
        assert!(text.contains("at least 40"), "{text}");
    }

    /// Every row the API returned is in the text, one line each: the
    /// using element at `path:line` and its name, its node type when it is
    /// not a function, the edge when it is not a call. The first line says
    /// once what a row is. The structured content is the API's answer.
    #[tokio::test]
    async fn every_row_returned_is_listed_with_the_users_name() {
        let (text, structured, _) = usages(120, json!({})).await;
        assert_eq!(structured["usages"].as_array().map(Vec::len), Some(100));
        let rows: Vec<&str> = text
            .lines()
            .filter(|line| {
                line.split_once(". ")
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            })
            .collect();
        assert_eq!(rows.len(), 100, "{text}");
        assert!(!text.contains("more usages"), "{text}");
        assert_eq!(rows[0], "1. cmd/main.go  main.go [module]");
        assert_eq!(rows[1], "2. pkg/types.go:1  types.go [module, IMPORTS]");
        assert_eq!(rows[2], "3. pkg/c002.go:12  Use002");
        assert_eq!(rows[99], "100. pkg/c099.go:109  Use099");
        let first = text.lines().next().unwrap_or_default();
        assert!(first.starts_with("Found at least 100 usages"), "{first}");
        assert!(
            first.contains("each row is the element that uses it, at the line where that element is defined, not the line of the use"),
            "{first}"
        );
        assert!(!text.contains("the call"), "{text}");
    }
}

/// Review tests for the graph tools' warm cache (ticket 243775e8). The warm cache is one store
/// for every gateway of a region, read and written under the gateway's own token: it gives a
/// row to any lookup that names the row's scope, model and key. A cached answer may be given
/// only to a caller the API would have given the same answer.
mod review_warm_cache_tests {
    use super::{GraphDependenciesTool, GraphRelatedTool, GraphTool, TestFixtures, ToolHandler};
    use crate::domains::caller_access::remember_for_test;
    use mcp_client::ContextStreamClient;
    use mcp_session::SessionManager;
    use mcp_types::acceleration_layer::{
        AccelerationLayer, McpAccelerationLayer, WarmCacheError, WarmCacheHit, WarmCacheLayer,
        WarmCacheLookup, WarmCacheProvider, WarmCachePut,
    };
    use mcp_types::tool::{ContentItem, ToolResult};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    const WORKSPACE: &str = "77777777-7777-4777-8777-777777777777";
    const PROJECT: &str = "88888888-8888-4888-8888-888888888888";
    const NODE: &str = "99999999-9999-4999-8999-999999999999";

    /// The shared store as a gateway sees it: one row per scope, model and cache key, given to
    /// any lookup that names the same four, whoever asks.
    #[derive(Default)]
    struct SharedStore {
        rows: Mutex<HashMap<(String, Uuid, String, String), Value>>,
        hits: AtomicUsize,
        puts: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl WarmCacheProvider for SharedStore {
        async fn get_read_model(
            &self,
            lookup: WarmCacheLookup,
        ) -> Result<Option<WarmCacheHit>, WarmCacheError> {
            let key = (
                lookup.scope.scope_type,
                lookup.scope.scope_id,
                lookup.model,
                lookup.cache_key,
            );
            let row = self.rows.lock().unwrap().get(&key).cloned();
            Ok(row.map(|payload| {
                self.hits.fetch_add(1, SeqCst);
                WarmCacheHit {
                    payload,
                    served_from: WarmCacheLayer::Postgres,
                    cache_hit: true,
                    stale: false,
                    generation: Some(1),
                    source_generation: Some(1),
                    etag: None,
                    freshness: Value::Null,
                }
            }))
        }

        async fn put_read_model(&self, put: WarmCachePut) -> Result<(), WarmCacheError> {
            let key = (
                put.scope.scope_type,
                put.scope.scope_id,
                put.model,
                put.cache_key,
            );
            self.rows.lock().unwrap().insert(key, put.payload);
            self.puts.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    struct Layer(Arc<SharedStore>);

    impl McpAccelerationLayer for Layer {
        fn has_connection(&self) -> bool {
            true
        }

        fn is_enabled(&self) -> bool {
            true
        }

        fn warm_cache(&self) -> Option<Arc<dyn WarmCacheProvider>> {
            Some(self.0.clone())
        }
    }

    /// One request as the API received it.
    struct Asked {
        method: String,
        /// The path with its query.
        path: String,
        /// The caller's own key.
        key: String,
        /// The JSON body, or null.
        body: Value,
    }

    fn query_param<'a>(path: &'a str, name: &str) -> Option<&'a str> {
        path.split_once('?')?.1.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then_some(value)
        })
    }

    /// The API: `answer` gives each request its status and data. A status of 400 or more is
    /// sent as a refusal whose message is the data.
    async fn api(answer: fn(&Asked) -> (u16, Value)) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the API");
        let url = format!("http://{}", listener.local_addr().expect("API address"));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buffer = [0u8; 8192];
                    let head_end = loop {
                        if let Some(end) = raw.windows(4).position(|end| end == b"\r\n\r\n") {
                            break end;
                        }
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => raw.extend_from_slice(&buffer[..read]),
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                    let header = |name: &str| {
                        head.lines()
                            .skip(1)
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
                            .map(|(_, value)| value.trim().to_string())
                    };
                    let length: usize = header("content-length")
                        .and_then(|length| length.parse().ok())
                        .unwrap_or(0);
                    while raw.len() < head_end + 4 + length {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => raw.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
                    let asked = Asked {
                        method: request_line.next().unwrap_or_default().to_string(),
                        path: request_line.next().unwrap_or_default().to_string(),
                        key: header("x-api-key").unwrap_or_default(),
                        body: serde_json::from_slice(raw.get(head_end + 4..).unwrap_or_default())
                            .unwrap_or(Value::Null),
                    };
                    let (status, data) = answer(&asked);
                    let (reason, body) = if status < 400 {
                        ("OK", json!({"success": true, "data": data}))
                    } else {
                        (
                            "Forbidden",
                            json!({
                                "success": false,
                                "error": {"code": "FORBIDDEN", "message": data},
                            }),
                        )
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        url
    }

    fn project() -> Value {
        json!({"id": PROJECT, "name": "Review graph project", "workspace_id": WORKSPACE})
    }

    /// One gateway's client and session, with the warm cache on.
    fn gateway(
        api_url: String,
        store: &Arc<SharedStore>,
    ) -> (ContextStreamClient, Arc<SessionManager>, AccelerationLayer) {
        let mut config = TestFixtures::test_config();
        config.api_url = api_url;
        config.api_key = None;
        config.default_workspace_id = None;
        config.default_project_id = None;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let layer: AccelerationLayer = Arc::new(Layer(store.clone()));
        (client, session, layer)
    }

    /// A caller's call, with their own cache identity and their own key, as the hosted
    /// transport sets them.
    async fn call_as(
        tool: &dyn ToolHandler,
        caller: &str,
        input: Value,
    ) -> mcp_types::Result<ToolResult> {
        let auth = mcp_types::AuthOverride {
            api_key: Some(format!("{caller}-key")),
            ..Default::default()
        };
        mcp_client::run_with_caller_cache_identity(format!("csuc:v2:k:{caller}"), || {
            mcp_client::run_with_auth_override(auth, || tool.execute(input))
        })
        .await
    }

    /// Everything the caller is shown: the text and the structured answer.
    fn shown(result: &ToolResult) -> String {
        let mut shown = String::new();
        for item in &result.content {
            if let ContentItem::Text { text } = item {
                shown.push_str(text);
            }
        }
        if let Some(structured) = &result.structured_content {
            shown.push_str(&structured.to_string());
        }
        shown
    }

    fn from_warm_cache(result: &ToolResult) -> bool {
        result
            .content
            .iter()
            .any(|item| matches!(item, ContentItem::Text { text } if text.contains("[WARM_CACHE]")))
    }

    /// The write-back runs on a task of its own: it is waited for, a minute at most, which
    /// only catches one that never comes.
    async fn until_written(store: &SharedStore, puts: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while store.puts.load(SeqCst) < puts && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(store.puts.load(SeqCst), puts, "the write-back landed");
    }

    fn knowledge_node(id: u128, name: &str) -> Value {
        json!({"id": Uuid::from_u128(id).to_string(), "name": name, "kind": "concept", "path": ""})
    }

    /// graph_related reads the knowledge graph, which the API answers with the nodes its caller
    /// may read: their own personal nodes and the nodes of the projects open to them.
    #[tokio::test]
    async fn review_a_members_cached_related_nodes_are_never_another_members_answer() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let api_url = api(|asked| {
            if asked.method != "POST" || asked.path != "/api/v1/graph/knowledge/related" {
                return (200, json!({}));
            }
            let shared = knowledge_node(0x4380_0401, "Shared architecture node");
            match asked.key.as_str() {
                "related-member-a-key" => (
                    200,
                    json!({
                        "nodes": [
                            knowledge_node(0x4380_0402, "Member A personal node"),
                            knowledge_node(0x4380_0403, "Restricted project roadmap node"),
                            shared,
                        ],
                        "edges": [],
                    }),
                ),
                "related-member-b-key" => (200, json!({"nodes": [shared], "edges": []})),
                _ => (200, json!({})),
            }
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = GraphRelatedTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        // Both were checked to read the workspace.
        remember_for_test("csuc:v2:k:related-member-a", workspace, None, true);
        remember_for_test("csuc:v2:k:related-member-b", workspace, None, true);
        let ask = json!({"node_id": NODE, "workspace_id": WORKSPACE});

        let first = call_as(&tool, "related-member-a", ask.clone())
            .await
            .expect("member A's answer");
        assert!(!from_warm_cache(&first));
        assert!(shown(&first).contains("Member A personal node"));
        until_written(&store, 1).await;

        // A's repeat is served from the cache: the speed it is kept for.
        let again = call_as(&tool, "related-member-a", ask.clone())
            .await
            .expect("member A's repeat");
        assert!(from_warm_cache(&again), "{}", shown(&again));

        let other = call_as(&tool, "related-member-b", ask)
            .await
            .expect("member B's answer");
        let seen = shown(&other);
        assert!(
            !seen.contains("Member A personal node"),
            "member B was shown member A's personal node: {seen}"
        );
        assert!(
            !seen.contains("Restricted project roadmap node"),
            "member B was shown a node of a project they cannot read: {seen}"
        );
        assert!(seen.contains("Shared architecture node"), "{seen}");
        assert_eq!(store.hits.load(SeqCst), 1, "only A's own repeat was a hit");
    }

    /// A code-graph answer is kept for its project and shared by the project's readers. It is
    /// still the answer to one request: unused code of one element type is not unused code of
    /// another.
    #[tokio::test]
    async fn review_a_cached_unused_code_list_is_not_the_answer_for_another_element_type() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let project_id: Uuid = PROJECT.parse().unwrap();
        let api_url = api(|asked| {
            if asked.path == format!("/api/v1/projects/{PROJECT}") {
                return (200, project());
            }
            if !asked
                .path
                .starts_with(&format!("/api/v1/graph/unused-code/{PROJECT}"))
            {
                return (200, json!({}));
            }
            match query_param(&asked.path, "element_type") {
                Some("function") => (
                    200,
                    json!({
                        "unused_elements": [{"name": "unused_function_alpha", "element_type": "Function", "file_path": "src/alpha.rs"}],
                        "total_count": 1,
                    }),
                ),
                Some("type") => (
                    200,
                    json!({
                        "unused_elements": [{"name": "UnusedTypeBeta", "element_type": "Type", "file_path": "src/beta.rs"}],
                        "total_count": 1,
                    }),
                ),
                _ => (200, json!({"unused_elements": [], "total_count": 0})),
            }
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = GraphTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        remember_for_test("csuc:v2:k:unused-shape-reader", workspace, None, true);
        remember_for_test(
            "csuc:v2:k:unused-shape-reader",
            workspace,
            Some(project_id),
            true,
        );
        let ask = |element_type: &str| {
            json!({
                "action": "unused_code",
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "element_type": element_type,
            })
        };

        let functions = call_as(&tool, "unused-shape-reader", ask("function"))
            .await
            .expect("unused functions");
        assert!(
            shown(&functions).contains("unused_function_alpha"),
            "{}",
            shown(&functions)
        );
        until_written(&store, 1).await;

        let types = call_as(&tool, "unused-shape-reader", ask("type"))
            .await
            .expect("unused types");
        let seen = shown(&types);
        assert!(
            seen.contains("UnusedTypeBeta") && !seen.contains("unused_function_alpha"),
            "the unused types were answered with the cached unused functions: {seen}"
        );
    }

    /// The same for a page: the cycles at one offset are not the cycles at another.
    #[tokio::test]
    async fn review_a_cached_page_of_cycles_is_not_the_answer_for_another_page() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let project_id: Uuid = PROJECT.parse().unwrap();
        let api_url = api(|asked| {
            if asked.path == format!("/api/v1/projects/{PROJECT}") {
                return (200, project());
            }
            if !asked
                .path
                .starts_with(&format!("/api/v1/graph/circular-dependencies/{PROJECT}"))
            {
                return (200, json!({}));
            }
            let (first, offset) = match query_param(&asked.path, "offset") {
                Some("1") => ("src/cycle_page_two_gamma.rs", 1),
                _ => ("src/cycle_page_one_alpha.rs", 0),
            };
            (
                200,
                json!({
                    "cycles": [{"cycle": [first, "src/shared_hub.rs", first]}],
                    "total_count": 2,
                    "offset": offset,
                }),
            )
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = GraphTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        remember_for_test("csuc:v2:k:cycles-page-reader", workspace, None, true);
        remember_for_test(
            "csuc:v2:k:cycles-page-reader",
            workspace,
            Some(project_id),
            true,
        );
        let ask = |offset: i64| {
            json!({
                "action": "circular_dependencies",
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "limit": 1,
                "offset": offset,
            })
        };

        let page_one = call_as(&tool, "cycles-page-reader", ask(0))
            .await
            .expect("the first page");
        assert!(
            shown(&page_one).contains("cycle_page_one_alpha"),
            "{}",
            shown(&page_one)
        );
        until_written(&store, 1).await;

        let page_two = call_as(&tool, "cycles-page-reader", ask(1))
            .await
            .expect("the second page");
        let seen = shown(&page_two);
        assert!(
            seen.contains("cycle_page_two_gamma") && !seen.contains("cycle_page_one_alpha"),
            "the second page of cycles was answered with the cached first page: {seen}"
        );
    }

    /// The API answers a code-graph query by its caller's plan too: function and type targets
    /// of graph_dependencies are refused to a caller on the lite graph tier, and impact,
    /// call paths, cycles and unused code to any caller below the full tier. A row kept for
    /// the project is given to every reader of it.
    #[tokio::test]
    async fn review_a_full_tier_code_graph_answer_is_not_served_to_a_reader_the_api_refuses() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let project_id: Uuid = PROJECT.parse().unwrap();
        let api_url = api(|asked| {
            if asked.path == format!("/api/v1/projects/{PROJECT}") {
                return (200, project());
            }
            if asked.method != "POST" || asked.path != "/api/v1/graph/dependencies" {
                return (200, json!({}));
            }
            match asked.key.as_str() {
                "full-tier-reader-key" => (
                    200,
                    json!({
                        "dependencies": [{"name": "full_tier_dependency", "file_path": "src/billing.rs"}],
                        "reverse_dependencies": [],
                    }),
                ),
                _ => (
                    403,
                    json!("Full graph dependencies are disabled by the current configuration"),
                ),
            }
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = GraphDependenciesTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        for reader in ["csuc:v2:k:full-tier-reader", "csuc:v2:k:lite-tier-reader"] {
            remember_for_test(reader, workspace, None, true);
            remember_for_test(reader, workspace, Some(project_id), true);
        }
        let ask = json!({
            "target_type": "function",
            "target_id": "charge_card",
            "workspace_id": WORKSPACE,
            "project_id": PROJECT,
        });

        let full = call_as(&tool, "full-tier-reader", ask.clone())
            .await
            .expect("the full-tier reader's answer");
        assert!(
            shown(&full).contains("full_tier_dependency"),
            "{}",
            shown(&full)
        );
        until_written(&store, 1).await;

        match call_as(&tool, "lite-tier-reader", ask).await {
            Err(_) => {}
            Ok(result) => {
                let seen = shown(&result);
                assert!(
                    !seen.contains("full_tier_dependency"),
                    "a reader the API refuses was given another reader's cached answer: {seen}"
                );
            }
        }
    }

    /// The text of a JSON body field, or "none".
    fn sent(body: &Value, pointer: &str) -> String {
        match body.pointer(pointer) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Null) | None => "none".to_string(),
            Some(other) => other.to_string(),
        }
    }

    /// graph_impact: the same reader asking about the same target with another element name,
    /// target type or change type is answered by the API, not with the cached answer.
    #[tokio::test]
    async fn review_an_impact_answer_is_kept_for_its_exact_request() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let project_id: Uuid = PROJECT.parse().unwrap();
        let api_url = api(|asked| {
            if asked.path == format!("/api/v1/projects/{PROJECT}") {
                return (200, project());
            }
            if asked.method != "POST" || asked.path != "/api/v1/graph/impact-analysis" {
                return (200, json!({}));
            }
            let answer = format!(
                "impact-of-{}-{}-{}",
                sent(&asked.body, "/change_type"),
                sent(&asked.body, "/element_name"),
                sent(&asked.body, "/target/type"),
            );
            (
                200,
                json!({
                    "directly_affected": 1,
                    "affected_functions": [answer],
                    "affected_modules": [],
                    "risk_level": "Low",
                    "recommendations": [],
                }),
            )
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = super::GraphImpactTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        remember_for_test("csuc:v2:k:impact-shape-reader", workspace, None, true);
        remember_for_test(
            "csuc:v2:k:impact-shape-reader",
            workspace,
            Some(project_id),
            true,
        );
        let ask = |element_name: &str, target_type: &str, change_type: &str| {
            json!({
                "target_id": "charge_card",
                "element_name": element_name,
                "target_type": target_type,
                "change_type": change_type,
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
            })
        };

        let first = call_as(
            &tool,
            "impact-shape-reader",
            ask("charge_card", "function", "modify_signature"),
        )
        .await
        .expect("the first impact answer");
        assert!(
            shown(&first).contains("impact-of-modify_signature-charge_card-function"),
            "{}",
            shown(&first)
        );
        until_written(&store, 1).await;

        // The same request again is the cached answer...
        let again = call_as(
            &tool,
            "impact-shape-reader",
            ask("charge_card", "function", "modify_signature"),
        )
        .await
        .expect("the repeat");
        assert!(from_warm_cache(&again), "{}", shown(&again));

        // ...and each other request is its own.
        for (element_name, target_type, change_type, expected) in [
            (
                "charge_card",
                "function",
                "delete",
                "impact-of-delete-charge_card-function",
            ),
            (
                "charge_card_v2",
                "function",
                "modify_signature",
                "impact-of-modify_signature-charge_card_v2-function",
            ),
            (
                "charge_card",
                "type",
                "modify_signature",
                "impact-of-modify_signature-charge_card-type",
            ),
        ] {
            let other = call_as(
                &tool,
                "impact-shape-reader",
                ask(element_name, target_type, change_type),
            )
            .await
            .expect("another impact request");
            let seen = shown(&other);
            assert!(
                !from_warm_cache(&other) && seen.contains(expected),
                "impact ({element_name}, {target_type}, {change_type}) was answered with another request's cached answer: {seen}"
            );
        }
    }

    /// graph(action="call_path"): the same reader asking for the same source and target with
    /// another source type, target type or depth is answered by the API.
    #[tokio::test]
    async fn review_a_call_path_answer_is_kept_for_its_exact_request() {
        let workspace: Uuid = WORKSPACE.parse().unwrap();
        let project_id: Uuid = PROJECT.parse().unwrap();
        let api_url = api(|asked| {
            if asked.path == format!("/api/v1/projects/{PROJECT}") {
                return (200, project());
            }
            if asked.method != "POST" || asked.path != "/api/v1/graph/call-paths" {
                return (200, json!({}));
            }
            let answer = format!(
                "path-of-{}-{}-{}",
                sent(&asked.body, "/source/type"),
                sent(&asked.body, "/target/type"),
                sent(&asked.body, "/max_depth"),
            );
            (
                200,
                json!({"paths": [{"functions": ["checkout", answer, "charge_card"]}]}),
            )
        })
        .await;
        let store = Arc::new(SharedStore::default());
        let (client, session, layer) = gateway(api_url, &store);
        let tool = GraphTool::with_session_atlas_and_acceleration(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
            layer,
        );
        remember_for_test("csuc:v2:k:call-path-shape-reader", workspace, None, true);
        remember_for_test(
            "csuc:v2:k:call-path-shape-reader",
            workspace,
            Some(project_id),
            true,
        );
        let ask = |source_type: &str, target_type: &str, max_depth: i64| {
            json!({
                "action": "call_path",
                "source_type": source_type,
                "source_id": "checkout",
                "target_type": target_type,
                "target_id": "charge_card",
                "max_depth": max_depth,
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
            })
        };

        let first = call_as(
            &tool,
            "call-path-shape-reader",
            ask("function", "function", 3),
        )
        .await
        .expect("the first call path");
        assert!(
            shown(&first).contains("path-of-function-function-3"),
            "{}",
            shown(&first)
        );
        until_written(&store, 1).await;

        let again = call_as(
            &tool,
            "call-path-shape-reader",
            ask("function", "function", 3),
        )
        .await
        .expect("the repeat");
        assert!(from_warm_cache(&again), "{}", shown(&again));

        for (source_type, target_type, max_depth, expected) in [
            ("function", "function", 6, "path-of-function-function-6"),
            ("method", "function", 3, "path-of-method-function-3"),
            ("function", "module", 3, "path-of-function-module-3"),
        ] {
            let other = call_as(
                &tool,
                "call-path-shape-reader",
                ask(source_type, target_type, max_depth),
            )
            .await
            .expect("another call path");
            let seen = shown(&other);
            assert!(
                !from_warm_cache(&other) && seen.contains(expected),
                "call_path ({source_type}, {target_type}, {max_depth}) was answered with another request's cached answer: {seen}"
            );
        }
    }
}

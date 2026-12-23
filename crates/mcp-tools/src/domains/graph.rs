//! Graph domain tools: dependencies, impact, related, call_path, ingest, outbox, path,
//! circular_dependencies, unused_code, complexity_metrics, quality_trends, quality_history,
//! quality_freshness, quality_snapshot, contradictions.

use async_trait::async_trait;
use futures::{stream, StreamExt};
use mcp_client::{
    CallPathParams, ContextStreamClient, GraphDependenciesParams, GraphImpactParams,
    GraphRelatedParams, GraphTarget,
};
use mcp_session::SessionManager;
use mcp_types::{
    config::Config,
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

use crate::domains::scope::{resolve_read_scope, ResolvedReadScope};
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

// ============================================================================
// Graph Related Tool
// ============================================================================

/// Input for graph related.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphRelatedInput {
    pub node_id: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub max_depth: Option<i64>,
    pub relation_types: Option<Vec<String>>,
}

/// Graph related tool handler.
pub struct GraphRelatedTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    /// Legacy no-op layer retained for read-through compatibility via
    /// `AtlasWarmCacheKind::RelatedNodes`
    /// (2-min TTL). Same agentic-burst access pattern as
    /// graph_dependencies, lower volume but the cache is essentially
    /// free at this size.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
}

impl GraphRelatedTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self::with_session(
            client.clone(),
            Arc::new(SessionManager::new(client, Config::default())),
        )
    }

    pub fn with_session(client: ContextStreamClient, session: Arc<SessionManager>) -> Self {
        Self::with_session_and_atlas(client, session, mcp_types::atlas_layer::noop_layer())
    }

    pub fn with_session_and_atlas(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self::with_session_atlas_and_acceleration(
            client,
            session,
            atlas_layer,
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        )
    }

    pub fn with_session_atlas_and_acceleration(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
        acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
            acceleration_layer,
        }
    }
}

#[async_trait]
impl ToolHandler for GraphRelatedTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: GraphRelatedInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        let node_id = Uuid::parse_str(&input.node_id)
            .map_err(|_| Error::Validation("node_id must be a valid UUID".to_string()))?;

        let scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;

        let params = GraphRelatedParams {
            node_id,
            workspace_id: scope.workspace_id,
            project_id: scope.project_id,
            max_depth: input.max_depth,
            relation_types: input.relation_types.clone(),
        };

        // Cache (workspace, project, node, depth, relation_types) in
        // RelatedNodes (2-min TTL). Lookup hard-capped at 50ms; miss
        // = primary unchanged. The API answers with the knowledge nodes
        // its caller may read (their own personal nodes, the projects
        // open to them), so the answer is kept for its reader only: the
        // warm cache keys it by `user_scope`.
        let cache_depth = input.max_depth;
        let cache_relations = input.relation_types.clone();
        let reader = crate::domains::atlas_warm_cache::current_user_scope_token();
        let cached_related = if let Some(ws) = scope.workspace_id {
            let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                workspace_id: ws,
                project_id: scope.project_id,
                scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_related_query(
                    ws,
                    scope.project_id,
                    node_id,
                    cache_depth,
                    cache_relations.as_deref(),
                ),
                user_scope: reader.clone(),
            };
            crate::domains::atlas_warm_cache::try_lookup_accelerated(
                &self.client,
                &self.acceleration_layer,
                &self.atlas_layer,
                mcp_types::atlas_layer::AtlasWarmCacheKind::RelatedNodes,
                fed_scope,
                60, // primary baseline ms — graph_related is fast on a warm graph
            )
            .await
        } else {
            None
        };

        let (mut result, warm_cache_hit, warm_cache_age_ms) = if let Some(bundle) = cached_related {
            let age_ms = bundle.age_ms;
            (bundle.payload, true, age_ms)
        } else {
            let primary = self.client.graph_related(params).await?;
            if let Some(ws) = scope.workspace_id {
                let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                    workspace_id: ws,
                    project_id: scope.project_id,
                    scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_related_query(
                        ws,
                        scope.project_id,
                        node_id,
                        cache_depth,
                        cache_relations.as_deref(),
                    ),
                    user_scope: reader,
                };
                crate::domains::atlas_warm_cache::put_accelerated_in_background(
                    self.acceleration_layer.clone(),
                    self.atlas_layer.clone(),
                    mcp_types::atlas_layer::AtlasWarmCacheKind::RelatedNodes,
                    fed_scope,
                    primary.clone(),
                );
            }
            (primary, false, None)
        };

        if warm_cache_hit {
            stamp_warm_cache_metadata(&mut result, "graph_related", warm_cache_age_ms);
        }

        // Format results
        let nodes = result
            .get("nodes")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let edges = result
            .get("edges")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);

        let mut text = format!(
            "Found {} related nodes and {} connections for node {}.\n\n",
            nodes, edges, input.node_id
        );
        if warm_cache_hit {
            text = warm_cache_prefixed_text("graph_related", warm_cache_age_ms, text);
        }

        // List nodes
        if let Some(nodes_arr) = result.get("nodes").and_then(|v| v.as_array()) {
            for (i, node) in nodes_arr.iter().take(10).enumerate() {
                let name = node
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown");
                let kind = node.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let path = node.get("path").and_then(|v| v.as_str()).unwrap_or("");

                text.push_str(&format!("{}. {} [{}]\n   {}\n", i + 1, name, kind, path));
            }

            if nodes_arr.len() > 10 {
                text.push_str(&format!("\n... and {} more nodes\n", nodes_arr.len() - 10));
            }
        }

        let mut output = ToolResult::with_structured(text, result);
        if let Some(note) = scope.note.as_deref() {
            output = output.with_prefix(format!("{}\n", note));
        }
        Ok(output)
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "graph_related".to_string(),
            title: "Find Related Code".to_string(),
            description: "Find code related to a given file, function, or concept.".to_string(),
            category: ToolCategory::Graph,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: Some("lite".to_string()),
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Find related nodes in the knowledge graph")
            .uuid(
                "node_id",
                "UUID of the node to find related nodes for",
                true,
            )
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("max_depth", "Maximum traversal depth (default: 2)", false)
            .string(
                "relation_types",
                "Filter by relation types (comma-separated)",
                false,
            )
            .build()
    }
}

// ============================================================================
// Graph Dependencies Tool
// ============================================================================

/// Input for graph dependencies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphDependenciesInput {
    /// Target type: module, function, type, or variable
    pub target_type: String,
    /// Target identifier (file path for modules, function/type/variable name otherwise)
    pub target_id: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub max_depth: Option<i64>,
    pub include_transitive: Option<bool>,
}

/// Graph dependencies tool handler.
pub struct GraphDependenciesTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    /// Legacy no-op layer retained for read-through compatibility via
    /// `AtlasWarmCacheKind::DependencyResult`
    /// (2-min TTL). Highest-volume relationship storage-touching graph endpoint, with
    /// the agentic-burst access pattern: agents revisit the same
    /// (target_type, target_id, depth, transitive) tuple multiple
    /// times in a single tool-use loop.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
}

impl GraphDependenciesTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self::with_session(
            client.clone(),
            Arc::new(SessionManager::new(client, Config::default())),
        )
    }

    pub fn with_session(client: ContextStreamClient, session: Arc<SessionManager>) -> Self {
        Self::with_session_and_atlas(client, session, mcp_types::atlas_layer::noop_layer())
    }

    pub fn with_session_and_atlas(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self::with_session_atlas_and_acceleration(
            client,
            session,
            atlas_layer,
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        )
    }

    pub fn with_session_atlas_and_acceleration(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
        acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
            acceleration_layer,
        }
    }
}

#[async_trait]
impl ToolHandler for GraphDependenciesTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: GraphDependenciesInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        if input.target_id.trim().is_empty() {
            return Err(Error::Validation("target_id is required".to_string()));
        }

        let scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;

        // Build target based on type
        let target = GraphTarget {
            target_type: input.target_type.clone(),
            id: if input.target_type.eq_ignore_ascii_case("module")
                || input.target_type.eq_ignore_ascii_case("file")
                || input.target_type.eq_ignore_ascii_case("path")
            {
                None
            } else {
                Some(input.target_id.clone())
            },
            path: if input.target_type.eq_ignore_ascii_case("module")
                || input.target_type.eq_ignore_ascii_case("file")
                || input.target_type.eq_ignore_ascii_case("path")
            {
                Some(input.target_id.clone())
            } else {
                None
            },
        };

        let params = GraphDependenciesParams {
            target,
            workspace_id: scope.workspace_id,
            project_id: scope.project_id,
            max_depth: input.max_depth,
            include_transitive: input.include_transitive,
        };

        // Highest-volume relationship storage endpoint (~17.5K calls/day vs the rest
        // combined). Cache the (workspace, project, target_type,
        // target, depth, transitive) tuple in the regional warm cache
        // (DependencyResult kind, 2-min TTL — covers the agentic-burst
        // window without serving wildly stale data once the agent
        // moves to a different target). Lookup hard-capped at 50ms;
        // miss = primary unchanged.
        let cache_target_type = input.target_type.clone();
        let cache_target_id = input.target_id.clone();
        let cache_depth = input.max_depth;
        let cache_transitive = input.include_transitive;
        let cached_deps = if let Some(ws) = scope.workspace_id {
            let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                workspace_id: ws,
                project_id: scope.project_id,
                scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_dependency_query(
                    ws,
                    scope.project_id,
                    &cache_target_type,
                    &cache_target_id,
                    cache_depth,
                    cache_transitive,
                ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
            };
            crate::domains::atlas_warm_cache::try_lookup_accelerated(
                &self.client,
                &self.acceleration_layer,
                &self.atlas_layer,
                mcp_types::atlas_layer::AtlasWarmCacheKind::DependencyResult,
                fed_scope,
                80, // primary baseline ms — graph_dependencies is hot but well-indexed
            )
            .await
        } else {
            None
        };

        let (mut result, warm_cache_hit, warm_cache_age_ms) = if let Some(bundle) = cached_deps {
            let age_ms = bundle.age_ms;
            (bundle.payload, true, age_ms)
        } else {
            let primary = self.client.graph_dependencies(params).await?;
            // Best-effort write-back so the next pod (or this pod's
            // next agent loop iteration) hits.
            if let Some(ws) = scope.workspace_id {
                let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                    workspace_id: ws,
                    project_id: scope.project_id,
                    scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_dependency_query(
                        ws,
                        scope.project_id,
                        &cache_target_type,
                        &cache_target_id,
                        cache_depth,
                        cache_transitive,
                    ),
                    user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                };
                crate::domains::atlas_warm_cache::put_accelerated_in_background(
                    self.acceleration_layer.clone(),
                    self.atlas_layer.clone(),
                    mcp_types::atlas_layer::AtlasWarmCacheKind::DependencyResult,
                    fed_scope,
                    primary.clone(),
                );
            }
            (primary, false, None)
        };

        let deps = result
            .get("dependencies")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let reverse = result
            .get("reverse_dependencies")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let agent_workflow = build_graph_agent_workflow(
            &self.client,
            &scope,
            "dependencies",
            deps + reverse,
            Some(&input.target_id),
        )
        .await;
        let recommendations = dependency_recommendations(deps, reverse);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("agent_workflow".to_string(), agent_workflow.clone());
        }
        attach_recommendations(&mut result, &recommendations);
        if warm_cache_hit {
            stamp_warm_cache_metadata(&mut result, "graph_dependencies", warm_cache_age_ms);
        }

        let mut text = format!(
            "Found {} dependencies and {} reverse dependencies for {} \"{}\".\n\n",
            deps, reverse, input.target_type, input.target_id
        );
        if warm_cache_hit {
            text = warm_cache_prefixed_text("graph_dependencies", warm_cache_age_ms, text);
        }
        text.push_str(&graph_agent_workflow_summary(&agent_workflow));
        text.push_str("\n\n");
        push_recommendations(&mut text, &recommendations);
        text.push('\n');

        if let Some(deps_arr) = result.get("dependencies").and_then(|v| v.as_array()) {
            for (i, dep) in deps_arr.iter().take(15).enumerate() {
                let node = dep.get("node");
                let name = node
                    .and_then(|n| n.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown");
                let kind = node
                    .and_then(|n| n.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let path = node
                    .and_then(|n| n.get("path").or_else(|| n.get("file_path")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                text.push_str(&format!("{}. {} [{}]\n   {}\n", i + 1, name, kind, path));
            }

            if deps_arr.len() > 15 {
                text.push_str(&format!(
                    "\n... and {} more dependencies\n",
                    deps_arr.len() - 15
                ));
            }
        }
        push_reverse_dependencies(&mut text, &result);

        let mut output = ToolResult::with_structured(text, result);
        if let Some(note) = scope.note.as_deref() {
            output = output.with_prefix(format!("{}\n", note));
        }
        Ok(output)
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "graph_dependencies".to_string(),
            title: "Analyze Dependencies".to_string(),
            description: "Analyze dependencies of a file or function.".to_string(),
            category: ToolCategory::Graph,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: Some("lite".to_string()),
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Analyze dependencies")
            .string(
                "target_type",
                "Target type: module, function, type, or variable",
                true,
            )
            .string(
                "target_id",
                "Target identifier (file path for modules, name otherwise)",
                true,
            )
            .integer("max_depth", "Maximum traversal depth", false)
            .boolean(
                "include_transitive",
                "Include transitive dependencies",
                false,
            )
            .build()
    }
}

// ============================================================================
// Graph Impact Tool
// ============================================================================

/// Input for graph impact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphImpactInput {
    /// Target ID (e.g., function or file identifier)
    pub target_id: String,
    /// Target type: module, function, type, or variable
    pub target_type: Option<String>,
    /// Element name for the target
    pub element_name: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    /// Change type: modify_signature, delete, rename, etc.
    pub change_type: Option<String>,
}

/// Graph impact tool handler.
pub struct GraphImpactTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    /// Legacy no-op layer retained while graph warm-cache reads move to the
    /// public acceleration layer.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
}

impl GraphImpactTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self::with_session(
            client.clone(),
            Arc::new(SessionManager::new(client, Config::default())),
        )
    }

    pub fn with_session(client: ContextStreamClient, session: Arc<SessionManager>) -> Self {
        Self::with_session_and_atlas(client, session, mcp_types::atlas_layer::noop_layer())
    }

    pub fn with_session_and_atlas(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self::with_session_atlas_and_acceleration(
            client,
            session,
            atlas_layer,
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        )
    }

    pub fn with_session_atlas_and_acceleration(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
        acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
            acceleration_layer,
        }
    }
}

#[async_trait]
impl ToolHandler for GraphImpactTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: GraphImpactInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        if input.target_id.trim().is_empty() {
            return Err(Error::Validation("target_id is required".to_string()));
        }

        let scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;

        let element_name = input
            .element_name
            .clone()
            .unwrap_or_else(|| input.target_id.clone());
        let target_type = normalize_graph_target_type(input.target_type.clone(), &input.target_id);

        let params = GraphImpactParams {
            target_id: input.target_id.clone(),
            element_name,
            target_type,
            workspace_id: scope.workspace_id,
            project_id: scope.project_id,
            change_type: input.change_type.clone(),
        };

        // A8b: try the regional warm cache for this exact (workspace,
        // project, target and every parameter the API is sent) request, for
        // this reader. graph_impact is variable-length relationship storage;
        // cache hit serves <30ms vs primary's variable spike. Lookup
        // hard-capped at 50ms; cache miss = primary unchanged.
        let cache_target = crate::domains::atlas_warm_cache::graph_query_target(
            &params.target_id,
            &[
                ("element_name", Some(params.element_name.as_str())),
                ("target_type", params.target_type.as_deref()),
                ("change_type", params.change_type.as_deref()),
            ],
        );
        let cached_impact = if let Some(ws) = scope.workspace_id {
            let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                workspace_id: ws,
                project_id: scope.project_id,
                scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                    ws,
                    scope.project_id,
                    "impact",
                    &cache_target,
                ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
            };
            crate::domains::atlas_warm_cache::try_lookup_accelerated(
                &self.client,
                &self.acceleration_layer,
                &self.atlas_layer,
                mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                fed_scope,
                100, // primary baseline ms — graph_impact 60ms p50 with spikes
            )
            .await
        } else {
            None
        };

        let (result, cache_hit, cache_age_ms) = if let Some(bundle) = cached_impact {
            let age = bundle.age_ms;
            (bundle.payload, true, age)
        } else {
            let primary = self.client.graph_impact(params).await?;
            // Best-effort write-back so the next pod hits.
            if let Some(ws) = scope.workspace_id {
                let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                    workspace_id: ws,
                    project_id: scope.project_id,
                    scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                        ws,
                        scope.project_id,
                        "impact",
                        &cache_target,
                    ),
                    user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                };
                crate::domains::atlas_warm_cache::put_accelerated_in_background(
                    self.acceleration_layer.clone(),
                    self.atlas_layer.clone(),
                    mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                    fed_scope,
                    primary.clone(),
                );
            }
            (primary, false, None)
        };
        let _ = (cache_hit, cache_age_ms); // markers stamped into envelope below

        let text = format_impact_analysis_text(&input.target_id, &result);

        // A8b: stamp warm-cache provenance on the structured envelope
        // without changing the response shape clients consume.
        let mut result = result;
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                "served_from".to_string(),
                serde_json::Value::String(if cache_hit {
                    "regional_warm_cache".to_string()
                } else {
                    "primary_server".to_string()
                }),
            );
            obj.insert("cache_hit".to_string(), serde_json::Value::Bool(cache_hit));
            if let Some(age) = cache_age_ms {
                obj.insert(
                    "cache_age_ms".to_string(),
                    serde_json::Value::Number(age.into()),
                );
            }
        }
        let text = if cache_hit {
            format!(
                "[WARM_CACHE] graph_impact served from regional cache (age {}ms)\n{}",
                cache_age_ms.unwrap_or(0),
                text
            )
        } else {
            text
        };

        let mut output = ToolResult::with_structured(text, result);
        if let Some(note) = scope.note.as_deref() {
            output = output.with_prefix(format!("{}\n", note));
        }
        Ok(output)
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "graph_impact".to_string(),
            title: "Impact Analysis".to_string(),
            description: "Analyze the impact of changing a file or function.".to_string(),
            category: ToolCategory::Graph,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: Some("lite".to_string()),
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Analyze change impact")
            .string(
                "target_id",
                "Target identifier (file path or function name)",
                true,
            )
            .string(
                "target_type",
                "Target type: module, function, type, or variable",
                false,
            )
            .string(
                "element_name",
                "Element name (defaults to target_id)",
                false,
            )
            .string(
                "change_type",
                "Change type: modify_signature, delete, rename",
                false,
            )
            .build()
    }
}

// ============================================================================
// Unified Graph Tool
// ============================================================================

/// Input for the unified graph tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphInput {
    pub action: String,
    // Common fields
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub max_depth: Option<i64>,
    pub include_transitive: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    // Ingest fields
    pub wait: Option<bool>,
    pub requested_tier: Option<String>,
    pub idempotency_scope: Option<String>,
    // Dashboard quality fields
    pub element_type: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    // Dependencies/Impact target fields
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    // Impact specific
    pub file_path: Option<String>,
    pub element_name: Option<String>,
    pub change_type: Option<String>,
    // Related fields
    pub node_id: Option<String>,
    pub relation_types: Option<Vec<String>>,
    // Call path fields (source/target)
    pub source_type: Option<String>,
    pub source_id: Option<String>,
    // Path fields (node IDs)
    pub source_node_id: Option<String>,
    pub target_node_id: Option<String>,
    // Code-drift: recompute findings on demand before returning.
    pub refresh: Option<bool>,
    // Unified Entity Spine, Feature Lineage, Pre-Meeting Brief, Business Ops & Universal Ripple
    pub entity_id: Option<String>,
    pub query: Option<String>,
    pub kind: Option<String>,
    pub target_kind: Option<String>,
    pub canonical_name: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub external_refs: Option<Value>,
    pub attributes: Option<Value>,
    pub status: Option<String>,
    /// entity_upsert: the entity's visibility.
    pub is_personal: Option<bool>,
    pub from_entity_id: Option<String>,
    pub to_entity_id: Option<String>,
    pub relation_type: Option<String>,
    pub evidence_quote: Option<String>,
    pub event_type: Option<String>,
    pub metric_name: Option<String>,
    pub metric_value: Option<f64>,
    pub payload: Option<Value>,
    pub severity: Option<String>,
    pub idempotency_key: Option<String>,
    pub domain_pack: Option<String>,
    pub meeting_id: Option<String>,
    pub calendar_event_id: Option<String>,
    pub title: Option<String>,
    pub attendees: Option<Vec<String>>,
    pub agenda: Option<String>,
    pub direction: Option<String>,
    pub include_code: Option<bool>,
    pub include_linked_workspaces: Option<bool>,
    // File lists for impact and PR Graph Brief
    pub changed_files: Option<Vec<String>>,
    pub pull_number: Option<i64>,
    // Contradiction & code-drift resolution fields (resolve_contradiction, resolve_drift)
    pub relation_id: Option<String>,
    pub resolution: Option<String>,
    pub reason: Option<String>,
    pub trigger_drift_scan: Option<bool>,
    pub finding_id: Option<String>,
}

impl GraphInput {
    /// The two existing single-target forms take precedence. Treat each list
    /// entry as a path (including spaces) and keep the caller's first occurrence.
    fn take_impact_files(&mut self) -> Vec<String> {
        if !self.action.eq_ignore_ascii_case("impact")
            || self
                .target_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self
                .file_path
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return Vec::new();
        }
        let files = self.changed_files.take().unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        files
            .iter()
            .map(|s| s.trim())
            .filter(|path| !path.is_empty() && seen.insert(*path))
            .map(str::to_owned)
            .collect()
    }

    fn into_impact(self) -> Result<GraphImpactInput> {
        // A path can start with a capital letter, which would otherwise infer a type.
        let (target_id, target_type) = match self.target_id.filter(|id| !id.trim().is_empty()) {
            Some(id) => (id, self.target_type),
            None => {
                let path = self
                    .file_path
                    .filter(|path| !path.trim().is_empty())
                    .ok_or_else(|| {
                        Error::Validation(
                            "impact requires target_id, file_path or nonempty changed_files"
                                .to_string(),
                        )
                    })?;
                (
                    path,
                    self.target_type.or_else(|| Some("module".to_string())),
                )
            }
        };
        Ok(GraphImpactInput {
            element_name: self.element_name.or_else(|| Some(target_id.clone())),
            target_id,
            target_type,
            workspace_id: self.workspace_id,
            project_id: self.project_id,
            change_type: self.change_type,
        })
    }
}

/// Unified graph tool handler.
pub struct GraphTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    /// Legacy no-op layer retained while graph warm-cache reads move to the
    /// public acceleration layer.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
}

impl GraphTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self::with_session(
            client.clone(),
            Arc::new(SessionManager::new(client, Config::default())),
        )
    }

    pub fn with_session(client: ContextStreamClient, session: Arc<SessionManager>) -> Self {
        Self::with_session_and_atlas(client, session, mcp_types::atlas_layer::noop_layer())
    }

    pub fn with_session_and_atlas(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self::with_session_atlas_and_acceleration(
            client,
            session,
            atlas_layer,
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        )
    }

    pub fn with_session_atlas_and_acceleration(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
        acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
            acceleration_layer,
        }
    }
}

fn call_path_node_count(result: &Value) -> usize {
    if let Some(path) = result.get("path").and_then(|v| v.as_array()) {
        return path.len();
    }

    if let Some(first_path) = result
        .get("paths")
        .and_then(|v| v.as_array())
        .and_then(|paths| paths.first())
    {
        if let Some(functions) = first_path.get("functions").and_then(|v| v.as_array()) {
            return functions.len();
        }

        if let Some(length) = first_path.get("length").and_then(|v| v.as_u64()) {
            return length.saturating_add(1) as usize;
        }
    }

    if let Some(shortest_path_length) = result.get("shortest_path_length").and_then(|v| v.as_u64())
    {
        return shortest_path_length.saturating_add(1) as usize;
    }

    0
}

fn normalize_call_path_result(mut result: Value) -> Value {
    let first_functions = result
        .get("paths")
        .and_then(|v| v.as_array())
        .and_then(|paths| paths.first())
        .and_then(|path| path.get("functions"))
        .cloned();

    if let Some(obj) = result.as_object_mut() {
        if !obj.contains_key("path") {
            if let Some(functions) = first_functions {
                obj.insert("path".to_string(), functions);
            }
        }
    }

    result
}

/// Most call paths listed in the `call_path` text; the structured result keeps all.
const CALL_PATH_TEXT_MAX_PATHS: usize = 5;

/// The API's `max_depth` when the request leaves it out.
const CALL_PATH_DEFAULT_MAX_DEPTH: i64 = 5;

/// Text for `call_path`: one numbered line per path showing how each step is
/// made, so an agent sees where a path crosses services over HTTP or an event.
/// `hops[i]` joins `functions[i]` and `functions[i + 1]`; older APIs omit
/// `hops`, and a path whose hops do not line up is joined with plain calls.
fn render_call_paths(
    result: &Value,
    source_id: &str,
    target_id: Option<&str>,
    max_depth: Option<i64>,
) -> String {
    let mut paths = result
        .get("paths")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| {
            let functions = call_path_functions(path.get("functions")?);
            let hops = path
                .get("hops")
                .and_then(|v| v.as_array())
                .filter(|hops| hops.len() + 1 == functions.len());
            (!functions.is_empty()).then_some((functions, hops))
        })
        .collect::<Vec<_>>();
    if paths.is_empty() {
        // Older APIs return only the legacy first `path`.
        let functions = result
            .get("path")
            .map(call_path_functions)
            .unwrap_or_default();
        if !functions.is_empty() {
            paths.push((functions, None));
        }
    }

    if paths.is_empty() {
        let reported = result
            .get("paths")
            .and_then(|v| v.as_array())
            .map_or(0, |paths| paths.len());
        if reported > 0 {
            // Paths without function names: only the length is known.
            return format!(
                "Found call path with {} nodes.",
                call_path_node_count(result)
            );
        }
        let target = target_id
            .map(|target| format!(" to {}", target))
            .unwrap_or_default();
        return format!(
            "No call path found from {}{} within depth {}.",
            source_id,
            target,
            max_depth.unwrap_or(CALL_PATH_DEFAULT_MAX_DEPTH)
        );
    }

    let mut lines = paths
        .iter()
        .take(CALL_PATH_TEXT_MAX_PATHS)
        .enumerate()
        .map(|(index, (functions, hops))| {
            format!("{}. {}", index + 1, render_call_path_line(functions, *hops))
        })
        .collect::<Vec<_>>();
    let more = paths.len().saturating_sub(CALL_PATH_TEXT_MAX_PATHS);
    if more > 0 {
        lines.push(format!(
            "...and {} more path{} in the structured result.",
            more,
            if more == 1 { "" } else { "s" }
        ));
    }

    // Count each crossing once, even when several paths share it.
    let mut crossings = std::collections::BTreeSet::new();
    for (functions, hops) in &paths {
        for (index, hop) in hops.iter().flat_map(|hops| hops.iter()).enumerate() {
            let kind = hop.get("kind").and_then(|v| v.as_str()).unwrap_or("call");
            if matches!(kind, "http" | "event") {
                let via = hop.get("via").and_then(|v| v.as_str()).unwrap_or("");
                crossings.insert((kind, via, functions[index], functions[index + 1]));
            }
        }
    }
    if !crossings.is_empty() {
        let http = crossings
            .iter()
            .filter(|(kind, ..)| *kind == "http")
            .count();
        lines.push(format!(
            "Crosses services: {} HTTP hop(s), {} event hop(s).",
            http,
            crossings.len() - http
        ));
    }

    lines.join("\n")
}

fn call_path_functions(functions: &Value) -> Vec<&str> {
    functions
        .as_array()
        .map(|functions| functions.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default()
}

/// `Purchase -> Complete =http POST /inventory/grant=> Grant (2 steps)`.
fn render_call_path_line(functions: &[&str], hops: Option<&Vec<Value>>) -> String {
    let mut line = functions[0].to_string();
    for (index, function) in functions.iter().enumerate().skip(1) {
        match hops.map(|hops| &hops[index - 1]) {
            Some(hop) => line.push_str(&call_path_hop_joiner(hop)),
            None => line.push_str(" -> "),
        }
        line.push_str(function);
    }
    let steps = functions.len() - 1;
    format!(
        "{} ({} step{})",
        line,
        steps,
        if steps == 1 { "" } else { "s" }
    )
}

fn call_path_hop_joiner(hop: &Value) -> String {
    let kind = hop.get("kind").and_then(|v| v.as_str()).unwrap_or("call");
    let via = hop
        .get("via")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|via| !via.is_empty());
    match (kind, via) {
        ("indirect", _) => " -(registers)-> ".to_string(),
        ("http" | "event", Some(via)) => format!(" ={} {}=> ", kind, via),
        ("http" | "event", None) => format!(" ={}=> ", kind),
        _ => " -> ".to_string(),
    }
}

/// Text for the knowledge that refers to a piece of code (`/graph/knowledge/code`): knowledge
/// nodes grouped by type, then tasks and notes, then docs, each with how it refers to the code.
fn render_code_knowledge(result: &Value) -> String {
    let target = result
        .get("target")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("the code");
    let reason = |item: &Value| match item.get("reason").and_then(|v| v.as_str()) {
        Some("code_ref") => "records a reference to it",
        Some("code_ref_file") => "records a reference to its file",
        Some("mentions_symbol") => "names it",
        Some("mentions_path") => "names its file",
        Some("mentions_name") => "names it by name",
        _ => "refers to it",
    };
    let list = |key: &str| {
        result
            .get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let knowledge = list("knowledge");
    let events = list("events");
    let docs = list("docs");
    if knowledge.is_empty() && events.is_empty() && docs.is_empty() {
        return format!("No decisions, lessons, tasks or docs refer to {target} yet.");
    }
    let mut lines = vec![format!("Knowledge that refers to {target}:")];
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for item in &knowledge {
        let node_type = item
            .get("node")
            .and_then(|n| n.get("node_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("note")
            .to_string();
        match groups.iter_mut().find(|(t, _)| *t == node_type) {
            Some((_, items)) => items.push(item),
            None => groups.push((node_type, vec![item])),
        }
    }
    for (node_type, items) in &groups {
        lines.push(format!("{} ({}):", plural_heading(node_type), items.len()));
        for (i, item) in items.iter().enumerate() {
            let node = item.get("node").cloned().unwrap_or(Value::Null);
            let summary = node.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            let id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(format!("{}. {} ({}; {})", i + 1, summary, reason(item), id));
        }
    }
    if !events.is_empty() {
        lines.push(format!("Tasks and notes ({}):", events.len()));
        for (i, item) in events.iter().enumerate() {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(untitled)");
            let kind = item
                .get("event_type")
                .and_then(|v| v.as_str())
                .unwrap_or("event");
            lines.push(format!(
                "{}. [{}] {} ({})",
                i + 1,
                kind,
                title,
                reason(item)
            ));
        }
    }
    if !docs.is_empty() {
        lines.push(format!("Docs ({}):", docs.len()));
        for (i, item) in docs.iter().enumerate() {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(untitled)");
            lines.push(format!("{}. {} ({})", i + 1, title, reason(item)));
        }
    }
    lines.join("\n")
}

fn plural_heading(node_type: &str) -> String {
    let mut chars = node_type.chars();
    let head: String = chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    if head.ends_with('s') {
        head
    } else {
        format!("{head}s")
    }
}

/// `[decision] Grants are idempotent` for an item of a neighbourhood or path.
fn item_label(item: &Value) -> String {
    let kind = item
        .get("subtype")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("kind").and_then(|v| v.as_str()))
        .unwrap_or("item");
    let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
    format!("[{kind}] {title}")
}

/// Text for the items around one item (`/graph/knowledge/neighborhood`), by distance.
fn render_neighborhood(result: &Value) -> String {
    let center = result.get("center").cloned().unwrap_or(Value::Null);
    let neighbors = result
        .get("neighbors")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if neighbors.is_empty() {
        return format!("Nothing is linked to {}.", item_label(&center));
    }
    let mut lines = vec![format!("Linked to {}:", item_label(&center))];
    let mut depth_seen = 0;
    let mut n = 0;
    for neighbor in &neighbors {
        let depth = neighbor.get("depth").and_then(|v| v.as_u64()).unwrap_or(1);
        if depth != depth_seen {
            depth_seen = depth;
            n = 0;
            let count = neighbors
                .iter()
                .filter(|x| x.get("depth").and_then(|v| v.as_u64()) == Some(depth))
                .count();
            lines.push(if depth == 1 {
                format!("Directly ({count}):")
            } else {
                format!("{depth} links away ({count}):")
            });
        }
        n += 1;
        let item = neighbor.get("item").cloned().unwrap_or(Value::Null);
        let relation = neighbor
            .get("relation")
            .and_then(|v| v.as_str())
            .unwrap_or("linked");
        let arrow = match neighbor.get("direction").and_then(|v| v.as_str()) {
            Some("in") => format!("<- {relation}"),
            _ => format!("-> {relation}"),
        };
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(format!("{n}. {} ({arrow}; {id})", item_label(&item)));
    }
    lines.join("\n")
}

/// Text for a chain of links between two items (`/graph/knowledge/item-path`).
fn render_item_path(result: &Value) -> String {
    let items = result
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let links = result
        .get("links")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return "No path links these items within reach.".to_string();
    }
    let mut lines = vec![
        format!(
            "Path ({} link{}):",
            links.len(),
            if links.len() == 1 { "" } else { "s" }
        ),
        item_label(&items[0]),
    ];
    for (index, link) in links.iter().enumerate() {
        let previous_id = items[index].get("id").and_then(|v| v.as_str());
        let from_id = link
            .get("from")
            .and_then(|f| f.get("id"))
            .and_then(|v| v.as_str());
        let relation = link
            .get("relation")
            .and_then(|v| v.as_str())
            .unwrap_or("linked");
        let arrow = if from_id == previous_id {
            format!("-> {relation}")
        } else {
            format!("<- {relation}")
        };
        if let Some(next) = items.get(index + 1) {
            lines.push(format!("  {arrow} {}", item_label(next)));
        }
    }
    lines.join("\n")
}

/// Text for the decisions related to a knowledge node.
fn render_related_decisions(result: &Value) -> String {
    let nodes = result.as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        return "No decisions are related to this node.".to_string();
    }
    let mut lines = vec![format!("Related decisions ({}):", nodes.len())];
    for (i, node) in nodes.iter().enumerate() {
        let summary = node.get("summary").and_then(|v| v.as_str()).unwrap_or("");
        let id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(format!("{}. {} ({})", i + 1, summary, id));
    }
    lines.join("\n")
}

fn looks_like_type_identifier(target_id: &str) -> bool {
    let mut chars = target_id.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_uppercase())
}

fn normalize_graph_target_type(target_type: Option<String>, target_id: &str) -> Option<String> {
    let normalized = target_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase());

    match normalized.as_deref() {
        Some(
            "service" | "interface" | "enum" | "type_alias" | "typealias" | "model" | "provider"
            | "class" | "struct" | "trait",
        ) => Some("type".to_string()),
        Some("method" | "hook") => Some("function".to_string()),
        Some("file" | "path") => Some("module".to_string()),
        Some("data" | "const" | "constant") => Some("variable".to_string()),
        Some(value) => Some(value.to_string()),
        None if looks_like_type_identifier(target_id) => Some("type".to_string()),
        None => None,
    }
}

/// One usage as a line of the callers answer: `path:line  Name`, the line
/// being where the using element is defined, with its node type when it is
/// not a function and the edge when it is not a call (`[module, IMPORTS]`).
fn usage_row(usage: &Value) -> String {
    let text = |key: &str| usage.get(key).and_then(Value::as_str).unwrap_or_default();
    let file = Some(text("file_path"))
        .filter(|f| !f.is_empty())
        .unwrap_or("unknown");
    let mut row = match usage.get("line_number").and_then(Value::as_i64) {
        Some(line) => format!("{file}:{line}"),
        None => file.to_string(),
    };
    if !text("name").is_empty() {
        row.push_str("  ");
        row.push_str(text("name"));
    }
    let mut kinds: Vec<String> = Vec::new();
    let node_type = text("node_type").to_ascii_lowercase();
    if !node_type.is_empty() && node_type != "function" {
        kinds.push(node_type);
    }
    let edge = text("usage_type");
    if !edge.is_empty() && !edge.eq_ignore_ascii_case("calls") {
        kinds.push(edge.to_string());
    }
    if !kinds.is_empty() {
        row.push_str(&format!(" [{}]", kinds.join(", ")));
    }
    row
}

/// The usages target type: as given, else read from the id's shape. A path
/// is a module, and anything else is matched as any kind: the old default,
/// "component", matched no Python function or module, so usages answered 0
/// for targets with callers (#468).
fn normalize_usages_target_type(target_type: Option<String>, target_id: &str) -> String {
    normalize_graph_target_type(target_type, target_id).unwrap_or_else(|| {
        let id = target_id.trim();
        let path_like = !id.contains("::")
            && (id.contains('/')
                || id
                    .rsplit_once('.')
                    .is_some_and(|(stem, ext)| !stem.is_empty() && (1..=5).contains(&ext.len())));
        if path_like { "module" } else { "any" }.to_string()
    })
}

fn array_len_for_any_key(result: &Value, keys: &[&str]) -> usize {
    keys.iter()
        .find_map(|key| {
            result
                .get(*key)
                .and_then(|value| value.as_array())
                .map(|items| items.len())
        })
        .unwrap_or(0)
}

fn count_for_any_key(result: &Value, keys: &[&str], fallback: usize) -> usize {
    keys.iter()
        .find_map(|key| {
            result
                .get(*key)
                .and_then(|value| value.as_u64())
                .map(|count| count as usize)
        })
        .unwrap_or(fallback)
}

fn stamp_warm_cache_metadata(result: &mut Value, tool: &str, age_ms: Option<u64>) {
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "served_from".to_string(),
            Value::String("regional_warm_cache".to_string()),
        );
        obj.insert("cache_hit".to_string(), Value::Bool(true));
        obj.insert("cache_tool".to_string(), Value::String(tool.to_string()));
        obj.insert(
            "cache_marker".to_string(),
            Value::String("[WARM_CACHE]".to_string()),
        );
        if let Some(age) = age_ms {
            obj.insert("cache_age_ms".to_string(), json!(age));
        }
    }
}

fn warm_cache_prefixed_text(tool: &str, age_ms: Option<u64>, text: String) -> String {
    format!(
        "[WARM_CACHE] {} served from regional cache (age {}ms)\n{}",
        tool,
        age_ms.unwrap_or(0),
        text
    )
}

async fn build_graph_agent_workflow(
    client: &ContextStreamClient,
    scope: &ResolvedReadScope,
    analysis_kind: &str,
    finding_count: usize,
    focus: Option<&str>,
) -> Value {
    let team_plan = client.is_team_plan().await.unwrap_or(false);
    let workspace_visibility = match scope.workspace_id {
        Some(workspace_id) => client
            .get_workspace(workspace_id)
            .await
            .ok()
            .and_then(|workspace| workspace.visibility),
        None => None,
    };
    let shared_project =
        team_plan && matches!(workspace_visibility.as_deref(), Some("team" | "org"));
    let tracking_visibility = if shared_project { "team" } else { "personal" };
    let related_project_ids: Vec<String> = scope
        .related_project_ids
        .iter()
        .map(|project_id| project_id.to_string())
        .collect();

    let prompt_suggestions = match analysis_kind {
        "unused_code" => vec![
            "Verify false positives before deleting unused symbols",
            "Create a staged cleanup plan with tests before removals",
            "Open follow-up tickets for public API or generated-code exceptions",
        ],
        "circular_dependencies" => vec![
            "Find the safest dependency-cycle breakpoints",
            "Draft a small-batch migration plan for reviewers",
            "Create tickets for shared boundaries that need owner review",
        ],
        "dependencies" => vec![
            "Summarize direct imports and reverse-dependency blast radius",
            "Identify owner-facing review notes before refactoring",
            "Create a plan that separates safe local edits from boundary changes",
        ],
        _ => vec![
            "Summarize the graph findings",
            "Create a tracked plan before changing code",
            "Ask the user before launching an editing agent",
        ],
    };

    serde_json::json!({
        "analysis_kind": analysis_kind,
        "finding_count": finding_count,
        "focus": focus,
        "account_scope": {
            "team_plan": team_plan,
            "workspace_visibility": workspace_visibility,
            "project_shared_for_team": shared_project,
            "tracking_visibility": tracking_visibility,
            "related_project_ids": related_project_ids,
        },
        "agent_guidance": {
            "contextcode_opt_in": true,
            "summary": if shared_project {
                "Team/shared scope detected. Prefer team-visible tickets, todos, and plans for validated findings so other members can track ownership. Ask before using ContextCode to edit."
            } else {
                "Personal scope detected. Prefer personal tickets, todos, and plans unless the user chooses to share the project. Ask before using ContextCode to edit."
            },
            "recommended_tracking": ["plan", "ticket", "todo"],
            "prompt_suggestions": prompt_suggestions,
        }
    })
}

/// Most findings a quality analysis names in its text; the rest are paged.
const LISTED_FINDINGS_MAX: usize = 25;

/// The findings of a quality analysis, one per line, so a client that reads
/// only the text sees what the count counts (#480). Says where the page
/// starts and how to get the next one when the answer holds fewer than the
/// total.
fn listed_findings(
    result: &Value,
    keys: &[&str],
    total: usize,
    requested_offset: Option<i64>,
    line: fn(&Value) -> Option<String>,
) -> String {
    let Some(items) = keys
        .iter()
        .find_map(|key| result.get(*key).and_then(Value::as_array))
    else {
        return String::new();
    };
    let lines: Vec<String> = items
        .iter()
        .filter_map(line)
        .take(LISTED_FINDINGS_MAX)
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let offset = result
        .get("offset")
        .and_then(Value::as_u64)
        .map(|offset| offset as usize)
        .or_else(|| requested_offset.map(|offset| offset.max(0) as usize))
        .unwrap_or(0);
    let mut text = String::new();
    for line in &lines {
        text.push_str("\n- ");
        text.push_str(line);
    }
    let end = offset + lines.len();
    if offset > 0 || end < total {
        text.push_str(&format!(
            "\nShowing {}\u{2013}{end} of {total}.",
            offset + 1
        ));
        if end < total {
            text.push_str(&format!(" Pass offset={end} for more."));
        }
    }
    text
}

/// `a.py -> b.py -> a.py (Module, Medium)`.
fn cycle_line(cycle: &Value) -> Option<String> {
    let members: Vec<&str> = cycle
        .get("cycle")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if members.is_empty() {
        return None;
    }
    let mut line = members.join(" -> ");
    let details: Vec<&str> = ["cycle_type", "severity"]
        .iter()
        .filter_map(|key| cycle.get(*key).and_then(Value::as_str))
        .collect();
    if !details.is_empty() {
        line.push_str(&format!(" ({})", details.join(", ")));
    }
    Some(line)
}

/// `Function `_unused_helper` in util.py`.
fn unused_element_line(element: &Value) -> Option<String> {
    let name = element.get("name").and_then(Value::as_str)?;
    let kind = element
        .get("element_type")
        .and_then(Value::as_str)
        .unwrap_or("Element");
    match element.get("file_path").and_then(Value::as_str) {
        Some(path) if !path.is_empty() && path != name => {
            Some(format!("{kind} `{name}` in {path}"))
        }
        _ => Some(format!("{kind} `{name}`")),
    }
}

/// The complex and the long functions by name, as the summary counts them.
fn complexity_findings(result: &Value) -> String {
    let mut text = String::new();
    let rows = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_array)
            .map(|rows| rows.iter().take(LISTED_FINDINGS_MAX).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let place = |row: &Value| {
        let path = row.get("file_path").and_then(Value::as_str).unwrap_or("");
        match row.pointer("/line_range/0").and_then(Value::as_u64) {
            Some(line) if !path.is_empty() => format!(" in {path}:{line}"),
            _ if !path.is_empty() => format!(" in {path}"),
            _ => String::new(),
        }
    };
    let complex = rows("high_complexity_functions");
    if !complex.is_empty() {
        text.push_str("\nComplex functions:");
        for row in complex {
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            let score = row
                .get("complexity")
                .and_then(Value::as_u64)
                .map(|score| format!(", complexity {score}"))
                .unwrap_or_default();
            text.push_str(&format!("\n- `{name}`{}{score}", place(row)));
        }
    }
    let long = rows("long_functions");
    if !long.is_empty() {
        text.push_str("\nLong functions:");
        for row in long {
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            let lines = row
                .get("line_count")
                .and_then(Value::as_u64)
                .map(|lines| format!(", {lines} lines"))
                .unwrap_or_default();
            text.push_str(&format!("\n- `{name}`{}{lines}", place(row)));
        }
    }
    text
}

fn graph_agent_workflow_summary(workflow: &Value) -> String {
    let tracking_visibility = workflow
        .pointer("/account_scope/tracking_visibility")
        .and_then(|value| value.as_str())
        .unwrap_or("personal");
    let shared_project = workflow
        .pointer("/account_scope/project_shared_for_team")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let prompt = workflow
        .pointer("/agent_guidance/prompt_suggestions/0")
        .and_then(|value| value.as_str())
        .unwrap_or("Create a tracked plan before changing code");

    format!(
        "Agent workflow: ContextCode is opt-in. Suggested tracking visibility: {}{}. First prompt: {}.",
        tracking_visibility,
        if shared_project { " (shared team project)" } else { "" },
        prompt
    )
}

fn value_i64_at(result: &Value, pointer: &str) -> Option<i64> {
    result.pointer(pointer).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_u64().map(|count| count as i64))
    })
}

fn value_f64_at(result: &Value, pointer: &str) -> Option<f64> {
    result.pointer(pointer).and_then(|value| value.as_f64())
}

fn value_bool_at(result: &Value, pointer: &str) -> Option<bool> {
    result.pointer(pointer).and_then(|value| value.as_bool())
}

fn latest_data_point(result: &Value) -> Option<&Value> {
    result
        .get("data_points")
        .and_then(|value| value.as_array())
        .and_then(|points| points.last())
}

fn push_recommendations(text: &mut String, recommendations: &[String]) {
    if recommendations.is_empty() {
        return;
    }

    text.push_str("\nRecommendations:\n");
    for recommendation in recommendations.iter().take(5) {
        text.push_str("- ");
        text.push_str(recommendation);
        text.push('\n');
    }
}

fn attach_recommendations(result: &mut Value, recommendations: &[String]) {
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "recommendations".to_string(),
            serde_json::json!(recommendations),
        );
    }
}

fn dependency_recommendations(deps: usize, reverse: usize) -> Vec<String> {
    let mut recommendations = Vec::new();
    if reverse > 0 {
        recommendations.push(
            "Review reverse dependencies before refactoring; they define the change blast radius."
                .to_string(),
        );
    }
    if deps + reverse > 20 {
        recommendations.push(
            "Split changes into a small plan before editing because this target has broad graph reach."
                .to_string(),
        );
    }
    if reverse > 5 {
        recommendations.push(
            "Run graph(action=\"impact\") or graph(action=\"usages\") on high-risk symbols before changing public APIs."
                .to_string(),
        );
    }
    if recommendations.is_empty() {
        recommendations.push(
            "Dependency surface is small; local edits are likely low-risk after normal tests pass."
                .to_string(),
        );
    }
    recommendations
}

fn circular_dependency_recommendations(total_cycles: usize) -> Vec<String> {
    if total_cycles == 0 {
        return vec![
            "No dependency cycles surfaced; check graph(action=\"quality_trends\") to see whether this stayed clean over time."
                .to_string(),
        ];
    }

    vec![
        "Start with the shortest or most repeated cycle and extract a stable boundary module."
            .to_string(),
        "Create a tracked plan before editing cycles that cross package or owner boundaries."
            .to_string(),
        "After a fix, rerun graph(action=\"circular_dependencies\") and graph(action=\"quality_snapshot\") to capture the improvement."
            .to_string(),
    ]
}

fn unused_code_recommendations(total_unused: usize) -> Vec<String> {
    if total_unused == 0 {
        return vec![
            "No unused code surfaced; use graph(action=\"quality_history\") to confirm this is stable across saved scans."
                .to_string(),
        ];
    }

    vec![
        "Verify public API, generated-code, and dynamic-entrypoint false positives before deleting anything."
            .to_string(),
        "Remove unused code in small batches with focused tests for each affected module."
            .to_string(),
        "After cleanup, rerun graph(action=\"unused_code\") and graph(action=\"quality_snapshot\") to update dashboard history."
            .to_string(),
    ]
}

fn complexity_recommendations(result: &Value) -> Vec<String> {
    let complex = value_i64_at(result, "/summary/complex_function_count")
        .or_else(|| value_i64_at(result, "/total_complex"))
        .unwrap_or_else(|| array_len_for_any_key(result, &["high_complexity_functions"]) as i64);
    let long = value_i64_at(result, "/summary/long_function_count")
        .or_else(|| value_i64_at(result, "/total_long"))
        .unwrap_or_else(|| array_len_for_any_key(result, &["long_functions"]) as i64);

    let mut recommendations = Vec::new();
    if complex > 0 {
        recommendations.push(
            "Prioritize the highest-complexity functions; extract decision branches behind named helpers and add characterization tests first."
                .to_string(),
        );
    }
    if long > 0 {
        recommendations.push(
            "For long functions, split orchestration from pure calculations or IO adapters before changing behavior."
                .to_string(),
        );
    }
    if value_bool_at(result, "/needs_full_tier_reindex").unwrap_or(false) {
        recommendations.push(
            "Re-run graph(action=\"ingest\", wait=true) to refresh function-level graph data before acting on complexity results."
                .to_string(),
        );
    }
    if recommendations.is_empty() {
        recommendations.push(
            "Complexity looks healthy; keep this as a baseline with graph(action=\"quality_snapshot\")."
                .to_string(),
        );
    }
    recommendations
}

fn trend_recommendations(result: &Value) -> Vec<String> {
    let Some(latest) = latest_data_point(result) else {
        return vec![
            "No trend points are available yet; run graph(action=\"quality_snapshot\") after quality scans complete."
                .to_string(),
        ];
    };

    let circular = value_i64_at(latest, "/circular_deps").unwrap_or(0);
    let unused = value_i64_at(latest, "/unused_code").unwrap_or(0);
    let complex = value_i64_at(latest, "/complex_functions").unwrap_or(0);
    let long = value_i64_at(latest, "/long_functions").unwrap_or(0);
    let historical = value_bool_at(result, "/has_historical_data").unwrap_or(false);
    let mut recommendations = Vec::new();

    if !historical {
        recommendations.push(
            "This is a live point, not historical data; run graph(action=\"quality_snapshot\") to start persisted trend history."
                .to_string(),
        );
    }
    if circular > 0 {
        recommendations.push(
            "Circular dependency count is non-zero; run graph(action=\"circular_dependencies\") and plan the safest cycle breakpoints."
                .to_string(),
        );
    }
    if unused > 0 {
        recommendations.push(
            "Unused-code count is non-zero; run graph(action=\"unused_code\") and verify false positives before deleting."
                .to_string(),
        );
    }
    if complex > 0 || long > 0 {
        recommendations.push(
            "Complex or long functions are present; run graph(action=\"complexity_metrics\") and refactor highest-risk functions first."
                .to_string(),
        );
    }
    if recommendations.is_empty() {
        recommendations.push(
            "Latest trend point is clean; preserve it with periodic graph(action=\"quality_snapshot\") runs."
                .to_string(),
        );
    }
    recommendations
}

fn quality_history_recommendations(result: &Value) -> Vec<String> {
    let Some(runs) = result.get("runs").and_then(|value| value.as_array()) else {
        return vec!["No saved quality runs were returned; record a snapshot after running Code Health scans.".to_string()];
    };
    let Some(latest) = runs.first() else {
        return vec![
            "Run graph(action=\"circular_dependencies\"), graph(action=\"unused_code\"), graph(action=\"complexity_metrics\"), then graph(action=\"quality_snapshot\") to create history."
                .to_string(),
        ];
    };

    let open = value_i64_at(latest, "/open_count").unwrap_or(0);
    let resolved = value_i64_at(latest, "/resolved_count").unwrap_or(0);
    let regressed = value_i64_at(latest, "/regressed_count").unwrap_or(0);
    let mut recommendations = Vec::new();
    if regressed > 0 {
        recommendations.push(
            "Regressions are present; inspect the latest run and create follow-up tickets before new refactors."
                .to_string(),
        );
    }
    if open > 0 {
        recommendations.push(
            "Open findings remain; group them by risk and create a small remediation plan before editing."
                .to_string(),
        );
    }
    if resolved > 0 && regressed == 0 {
        recommendations.push(
            "Recent run resolved findings without regressions; record the remediation pattern as a decision or lesson if it should be reused."
                .to_string(),
        );
    }
    if recommendations.is_empty() {
        recommendations.push(
            "No open lifecycle movement surfaced; run fresh quality actions when preparing a refactor."
                .to_string(),
        );
    }
    recommendations
}

fn freshness_recommendations(result: &Value) -> Vec<String> {
    let analyses = result
        .get("analyses")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut recommendations = Vec::new();

    for analysis in analyses.iter() {
        let name = analysis
            .get("analysis")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");
        let has_cached_payload = analysis
            .get("has_cached_payload")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let job_state = analysis
            .get("job_state")
            .and_then(|value| value.as_str())
            .unwrap_or("idle");

        if job_state == "in_progress" {
            recommendations.push(format!(
                "{} is still running; retry freshness or the matching graph action before making final recommendations.",
                name
            ));
        } else if !has_cached_payload {
            let action = match name {
                "circular_dependencies" => "circular_dependencies",
                "unused_code" => "unused_code",
                "complexity_metrics" => "complexity_metrics",
                _ => "quality_snapshot",
            };
            recommendations.push(format!(
                "{} has no cached payload; run graph(action=\"{}\") to populate dashboard-quality data.",
                name, action
            ));
        }
    }

    if recommendations.is_empty() {
        recommendations.push(
            "Quality caches look populated; use graph(action=\"quality_trends\") and graph(action=\"quality_history\") for recommendations."
                .to_string(),
        );
    }
    recommendations
}

impl GraphTool {
    async fn execute_action(&self, input: GraphInput) -> Result<ToolResult> {
        // An unknown target_type was read as a function and answered "Found 0
        // dependencies … for banana" (#374).
        if let Some(target_type) = input.target_type.as_deref() {
            check_graph_target_type(target_type)?;
        }

        match input.action.to_lowercase().as_str() {
            "related" => {
                let node_id = input.node_id.ok_or_else(|| Error::Validation("node_id is required for related action".to_string()))?;
                // Relation types filter the knowledge graph proper; otherwise walk every kind.
                if input.relation_types.as_ref().is_some_and(|t| !t.is_empty()) {
                    let related_input = GraphRelatedInput {
                        node_id,
                        workspace_id: input.workspace_id.clone(),
                        project_id: input.project_id.clone(),
                        max_depth: input.max_depth,
                        relation_types: input.relation_types,
                    };
                    let tool = GraphRelatedTool::with_session_atlas_and_acceleration(
                        self.client.clone(),
                        self.session.clone(),
                        self.atlas_layer.clone(),
                        self.acceleration_layer.clone(),
                    );
                    return tool.execute(serde_json::to_value(&related_input).unwrap()).await;
                }
                let item_id = Uuid::parse_str(&node_id)
                    .map_err(|_| Error::Validation("node_id must be a valid UUID".to_string()))?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_neighborhood(item_id, scope.workspace_id, input.max_depth, None)
                    .await?;
                let mut output = ToolResult::with_structured(render_neighborhood(&result), result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "dependencies" | "deps" => {
                let target_type = input.target_type.unwrap_or_else(|| "function".to_string());
                let target_id = input.target_id.ok_or_else(|| Error::Validation("target_id is required for dependencies action".to_string()))?;
                let deps_input = GraphDependenciesInput {
                    target_type,
                    target_id,
                    workspace_id: input.workspace_id.clone(),
                    project_id: input.project_id.clone(),
                    max_depth: input.max_depth,
                    include_transitive: input.include_transitive,
                };
                let tool = GraphDependenciesTool::with_session_atlas_and_acceleration(
                    self.client.clone(),
                    self.session.clone(),
                    self.atlas_layer.clone(),
                    self.acceleration_layer.clone(),
                );
                tool.execute(serde_json::to_value(&deps_input).unwrap()).await
            }
            "impact" => {
                let impact_input = input.into_impact()?;
                // A8b: forward our atlas_layer so the delegated
                // GraphImpactTool sees the same regional warm cache.
                let tool = GraphImpactTool::with_session_atlas_and_acceleration(
                    self.client.clone(),
                    self.session.clone(),
                    self.atlas_layer.clone(),
                    self.acceleration_layer.clone(),
                );
                tool.execute(serde_json::to_value(&impact_input).unwrap()).await
            }
            "ingest" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_ingest(scope.workspace_id, scope.project_id, input.wait)
                    .await?;
                let status = result.get("status").and_then(|v| v.as_str()).unwrap_or("started");
                let mut text = format!("Graph ingest {}.", status);
                // wait=true returned at once with the build still queued (#370).
                if input.wait == Some(true)
                    && result.get("wait_honored").and_then(Value::as_bool) == Some(false)
                {
                    text.push_str(" The build runs in the background (wait is not supported here); graph(action=\"quality_freshness\") shows when the graph is built.");
                }
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "outbox_status" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_outbox_status(scope.workspace_id, scope.project_id)
                    .await?;
                let pending = result
                    .get("pending_count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let open = result
                    .get("open_count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let deadletter = result
                    .get("deadletter_count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let text = format!(
                    "Graph outbox status: {} open, {} pending, {} deadletter.",
                    open, pending, deadletter
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "outbox_canary" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_outbox_canary(
                        scope.workspace_id,
                        scope.project_id,
                        input.requested_tier.clone(),
                        input.idempotency_scope.clone(),
                    )
                    .await?;
                let lsn = result
                    .get("mutation_lsn")
                    .and_then(|v| v.as_i64())
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let status = result
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("queued");
                let text = format!(
                    "Graph outbox canary {} with mutation LSN {}.",
                    status, lsn
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "call_path" => {
                let source_type = input.source_type.ok_or_else(|| Error::Validation("source_type is required (e.g., 'function')".to_string()))?;
                let source_id = input.source_id.ok_or_else(|| Error::Validation("source_id is required (function identifier)".to_string()))?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let params = CallPathParams {
                    source_type,
                    source_id: source_id.clone(),
                    target_type: input.target_type,
                    target_id: input.target_id.clone(),
                    workspace_id: scope.workspace_id,
                    project_id: scope.project_id,
                    max_depth: input.max_depth,
                };

                // A8b: warm-cache lookup keyed by the source→target pair and
                // every parameter the API is sent, for this reader.
                let max_depth = params.max_depth.map(|depth| depth.to_string());
                let cache_target = crate::domains::atlas_warm_cache::graph_query_target(
                    &format!(
                        "{}->{}",
                        source_id,
                        input.target_id.as_deref().unwrap_or("_any")
                    ),
                    &[
                        ("source_type", Some(params.source_type.as_str())),
                        ("target_type", params.target_type.as_deref()),
                        ("max_depth", max_depth.as_deref()),
                    ],
                );
                let cached = if let Some(ws) = scope.workspace_id {
                    let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                        workspace_id: ws,
                        project_id: scope.project_id,
                        scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                            ws,
                            scope.project_id,
                            "call_path",
                            &cache_target,
                        ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                    };
                    crate::domains::atlas_warm_cache::try_lookup_accelerated(
                        &self.client,
                        &self.acceleration_layer,
                        &self.atlas_layer,
                        mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                        fed_scope,
                        100,
                    )
                    .await
                } else {
                    None
                };
                let (result, cache_hit, cache_age_ms) = if let Some(bundle) = cached {
                    let age = bundle.age_ms;
                    (bundle.payload, true, age)
                } else {
                    let primary = self.client.graph_call_path(params).await?;
                    let primary = normalize_call_path_result(primary);
                    if let Some(ws) = scope.workspace_id {
                        let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                            workspace_id: ws,
                            project_id: scope.project_id,
                            scope_hash:
                                crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                                    ws,
                                    scope.project_id,
                                    "call_path",
                                    &cache_target,
                                ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                        };
                        crate::domains::atlas_warm_cache::put_accelerated_in_background(
                            self.acceleration_layer.clone(),
                            self.atlas_layer.clone(),
                            mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                            fed_scope,
                            primary.clone(),
                        );
                    }
                    (primary, false, None)
                };

                let rendered = render_call_paths(
                    &result,
                    &source_id,
                    input.target_id.as_deref(),
                    input.max_depth,
                );
                let mut result = result;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "served_from".to_string(),
                        serde_json::Value::String(if cache_hit {
                            "regional_warm_cache".to_string()
                        } else {
                            "primary_server".to_string()
                        }),
                    );
                    obj.insert(
                        "cache_hit".to_string(),
                        serde_json::Value::Bool(cache_hit),
                    );
                    if let Some(age) = cache_age_ms {
                        obj.insert(
                            "cache_age_ms".to_string(),
                            serde_json::Value::Number(age.into()),
                        );
                    }
                }
                let text = if cache_hit {
                    warm_cache_prefixed_text("graph_call_path", cache_age_ms, rendered)
                } else {
                    rendered
                };
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "path" => {
                let source_id = input.source_node_id.ok_or_else(|| Error::Validation("source_node_id is required".to_string()))?;
                let target_id = input.target_node_id.ok_or_else(|| Error::Validation("target_node_id is required".to_string()))?;
                let source_uuid = Uuid::parse_str(&source_id).map_err(|_| Error::Validation("Invalid source_node_id UUID".to_string()))?;
                let target_uuid = Uuid::parse_str(&target_id).map_err(|_| Error::Validation("Invalid target_node_id UUID".to_string()))?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                // Items of any kinds: knowledge nodes, plans, tasks, notes, docs, tickets, handoffs.
                let result = self
                    .client
                    .graph_item_path(source_uuid, target_uuid, scope.workspace_id, input.max_depth)
                    .await?;
                let mut output = ToolResult::with_structured(render_item_path(&result), result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "circular_dependencies" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                // A8b: workspace-wide query, for this reader: the key holds the
                // `_workspace` sentinel target and the page asked for.
                let page_limit = input.limit.map(|limit| limit.to_string());
                let page_offset = input.offset.map(|offset| offset.to_string());
                let workspace_target = crate::domains::atlas_warm_cache::graph_query_target(
                    "_workspace",
                    &[("limit", page_limit.as_deref()), ("offset", page_offset.as_deref())],
                );
                let cached = if let Some(ws) = scope.workspace_id {
                    let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                        workspace_id: ws,
                        project_id: scope.project_id,
                        scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                            ws,
                            scope.project_id,
                            "circular_dependencies",
                            &workspace_target,
                        ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                    };
                    crate::domains::atlas_warm_cache::try_lookup_accelerated(
                        &self.client,
                        &self.acceleration_layer,
                        &self.atlas_layer,
                        mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                        fed_scope,
                        100,
                    )
                    .await
                } else {
                    None
                };
                let (result, cache_hit, cache_age_ms) = if let Some(bundle) = cached {
                    let age = bundle.age_ms;
                    (bundle.payload, true, age)
                } else {
                    let primary = self
                        .client
                        .graph_circular_dependencies(
                            scope.workspace_id,
                            scope.project_id,
                            input.limit,
                            input.offset,
                        )
                        .await?;
                    // A "graph is building" or "analysis running" answer is
                    // not kept (#467).
                    let building = primary.get("graph_building").and_then(Value::as_bool) == Some(true)
                        || primary
                            .get("analysis_status")
                            .and_then(|status| status.get("state"))
                            .and_then(Value::as_str)
                            == Some("in_progress");
                    if let (Some(ws), false) = (scope.workspace_id, building) {
                        let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                            workspace_id: ws,
                            project_id: scope.project_id,
                            scope_hash:
                                crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                                    ws,
                                    scope.project_id,
                                    "circular_dependencies",
                                    &workspace_target,
                                ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                        };
                        crate::domains::atlas_warm_cache::put_accelerated_in_background(
                            self.acceleration_layer.clone(),
                            self.atlas_layer.clone(),
                            mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                            fed_scope,
                            primary.clone(),
                        );
                    }
                    (primary, false, None)
                };

                let cycles = array_len_for_any_key(&result, &["cycles"]);
                let total_cycles = count_for_any_key(&result, &["total_count", "count"], cycles);
                let agent_workflow = build_graph_agent_workflow(
                    &self.client,
                    &scope,
                    "circular_dependencies",
                    total_cycles,
                    None,
                )
                .await;
                let mut result = result;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "served_from".to_string(),
                        serde_json::Value::String(if cache_hit {
                            "regional_warm_cache".to_string()
                        } else {
                            "primary_server".to_string()
                        }),
                    );
                    obj.insert(
                        "cache_hit".to_string(),
                        serde_json::Value::Bool(cache_hit),
                    );
                    if let Some(age) = cache_age_ms {
                        obj.insert(
                            "cache_age_ms".to_string(),
                            serde_json::Value::Number(age.into()),
                        );
                    }
                    obj.insert("agent_workflow".to_string(), agent_workflow.clone());
                }
                let recommendations = circular_dependency_recommendations(total_cycles);
                attach_recommendations(&mut result, &recommendations);
                let body = if total_cycles > 0 {
                    format!(
                        "Found {} circular dependency cycles.{}",
                        total_cycles,
                        listed_findings(&result, &["cycles"], total_cycles, input.offset, cycle_line)
                    )
                } else {
                    "No circular dependencies found.".to_string()
                };
                let mut text = if cache_hit {
                    format!(
                        "[WARM_CACHE] graph_circular_dependencies served from regional cache (age {}ms)\n{}",
                        cache_age_ms.unwrap_or(0),
                        body
                    )
                } else {
                    body
                };
                text = format!("{}\n{}", text, graph_agent_workflow_summary(&agent_workflow));
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "unused_code" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                // A8b: workspace-wide query, for this reader: the key holds the
                // `_workspace` sentinel target, the element type and the page.
                let page_limit = input.limit.map(|limit| limit.to_string());
                let page_offset = input.offset.map(|offset| offset.to_string());
                let workspace_target = crate::domains::atlas_warm_cache::graph_query_target(
                    "_workspace",
                    &[
                        ("element_type", input.element_type.as_deref()),
                        ("limit", page_limit.as_deref()),
                        ("offset", page_offset.as_deref()),
                    ],
                );
                let cached = if let Some(ws) = scope.workspace_id {
                    let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                        workspace_id: ws,
                        project_id: scope.project_id,
                        scope_hash: crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                            ws,
                            scope.project_id,
                            "unused_code",
                            &workspace_target,
                        ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                    };
                    crate::domains::atlas_warm_cache::try_lookup_accelerated(
                        &self.client,
                        &self.acceleration_layer,
                        &self.atlas_layer,
                        mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                        fed_scope,
                        100,
                    )
                    .await
                } else {
                    None
                };
                let (result, cache_hit, cache_age_ms) = if let Some(bundle) = cached {
                    let age = bundle.age_ms;
                    (bundle.payload, true, age)
                } else {
                    let primary = self
                        .client
                        .graph_unused_code(
                            scope.workspace_id,
                            scope.project_id,
                            input.limit,
                            input.offset,
                            input.element_type.as_deref(),
                        )
                        .await?;
                    // A "graph is building" or "analysis running" answer is
                    // not kept (#467).
                    let building = primary.get("graph_building").and_then(Value::as_bool) == Some(true)
                        || primary
                            .get("analysis_status")
                            .and_then(|status| status.get("state"))
                            .and_then(Value::as_str)
                            == Some("in_progress");
                    if let (Some(ws), false) = (scope.workspace_id, building) {
                        let fed_scope = mcp_types::atlas_layer::AtlasFederationScope {
                            workspace_id: ws,
                            project_id: scope.project_id,
                            scope_hash:
                                crate::domains::atlas_warm_cache::scope_hash_for_graph_query(
                                    ws,
                                    scope.project_id,
                                    "unused_code",
                                    &workspace_target,
                                ),
                user_scope: crate::domains::atlas_warm_cache::current_user_scope_token(),
                        };
                        crate::domains::atlas_warm_cache::put_accelerated_in_background(
                            self.acceleration_layer.clone(),
                            self.atlas_layer.clone(),
                            mcp_types::atlas_layer::AtlasWarmCacheKind::SubgraphSnapshot,
                            fed_scope,
                            primary.clone(),
                        );
                    }
                    (primary, false, None)
                };

                let unused = array_len_for_any_key(&result, &["unused_elements", "unused"]);
                let total_unused =
                    count_for_any_key(&result, &["total_count", "filtered_count", "count"], unused);
                let agent_workflow = build_graph_agent_workflow(
                    &self.client,
                    &scope,
                    "unused_code",
                    total_unused,
                    None,
                )
                .await;
                let mut result = result;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "served_from".to_string(),
                        serde_json::Value::String(if cache_hit {
                            "regional_warm_cache".to_string()
                        } else {
                            "primary_server".to_string()
                        }),
                    );
                    obj.insert(
                        "cache_hit".to_string(),
                        serde_json::Value::Bool(cache_hit),
                    );
                    if let Some(age) = cache_age_ms {
                        obj.insert(
                            "cache_age_ms".to_string(),
                            serde_json::Value::Number(age.into()),
                        );
                    }
                    obj.insert("agent_workflow".to_string(), agent_workflow.clone());
                }
                let recommendations = unused_code_recommendations(total_unused);
                attach_recommendations(&mut result, &recommendations);
                let body = if total_unused > 0 {
                    format!(
                        "Found {} potentially unused code elements.{}",
                        total_unused,
                        listed_findings(
                            &result,
                            &["unused_elements", "unused"],
                            total_unused,
                            input.offset,
                            unused_element_line,
                        )
                    )
                } else {
                    "No unused code detected.".to_string()
                };
                let mut text = if cache_hit {
                    format!(
                        "[WARM_CACHE] graph_unused_code served from regional cache (age {}ms)\n{}",
                        cache_age_ms.unwrap_or(0),
                        body
                    )
                } else {
                    body
                };
                text = format!("{}\n{}", text, graph_agent_workflow_summary(&agent_workflow));
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "complexity_metrics" | "complexity" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                let mut result = self
                    .client
                    .graph_complexity_metrics(
                        scope.workspace_id,
                        scope.project_id,
                        input.limit,
                        input.offset,
                    )
                    .await?;
                let complex = value_i64_at(&result, "/summary/complex_function_count")
                    .or_else(|| value_i64_at(&result, "/total_complex"))
                    .unwrap_or_else(|| {
                        array_len_for_any_key(&result, &["high_complexity_functions"]) as i64
                    });
                let long = value_i64_at(&result, "/summary/long_function_count")
                    .or_else(|| value_i64_at(&result, "/total_long"))
                    .unwrap_or_else(|| array_len_for_any_key(&result, &["long_functions"]) as i64);
                let avg = value_f64_at(&result, "/summary/avg_function_complexity");
                let recommendations = complexity_recommendations(&result);
                attach_recommendations(&mut result, &recommendations);

                let mut text = if let Some(avg) = avg {
                    format!(
                        "Complexity metrics: {} complex functions, {} long functions, average complexity {:.2}.",
                        complex, long, avg
                    )
                } else {
                    format!(
                        "Complexity metrics: {} complex functions and {} long functions.",
                        complex, long
                    )
                };
                text.push_str(&complexity_findings(&result));
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "quality_trends" | "code_quality_trends" | "trends" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                let mut result = self
                    .client
                    .graph_quality_trends(
                        scope.workspace_id,
                        scope.project_id,
                        input.limit,
                        input.start_date.as_deref(),
                        input.end_date.as_deref(),
                    )
                    .await?;
                let points = array_len_for_any_key(&result, &["data_points"]);
                let historical = value_bool_at(&result, "/has_historical_data").unwrap_or(false);
                let recommendations = trend_recommendations(&result);
                attach_recommendations(&mut result, &recommendations);

                let mut text = format!(
                    "Code Health trends returned {} data point{} (historical: {}).",
                    points,
                    if points == 1 { "" } else { "s" },
                    historical
                );
                if let Some(latest) = latest_data_point(&result) {
                    let date = latest
                        .get("date")
                        .and_then(|value| value.as_str())
                        .unwrap_or("latest");
                    let circular = value_i64_at(latest, "/circular_deps").unwrap_or(0);
                    let unused = value_i64_at(latest, "/unused_code").unwrap_or(0);
                    let complex = value_i64_at(latest, "/complex_functions").unwrap_or(0);
                    let long = value_i64_at(latest, "/long_functions").unwrap_or(0);
                    text.push_str(&format!(
                        "\nLatest ({date}): {circular} circular cycles, {unused} unused elements, {complex} complex functions, {long} long functions."
                    ));
                }
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "quality_history" | "code_quality_history" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                let mut result = self
                    .client
                    .graph_quality_history(scope.workspace_id, scope.project_id, input.limit)
                    .await?;
                let runs = array_len_for_any_key(&result, &["runs"]);
                let recommendations = quality_history_recommendations(&result);
                attach_recommendations(&mut result, &recommendations);

                let mut text = format!(
                    "Code Health history returned {} saved run{}.",
                    runs,
                    if runs == 1 { "" } else { "s" }
                );
                if let Some(latest) = result
                    .get("runs")
                    .and_then(|value| value.as_array())
                    .and_then(|runs| runs.first())
                {
                    let kind = latest
                        .get("analysis_kind")
                        .and_then(|value| value.as_str())
                        .unwrap_or("quality");
                    let open = value_i64_at(latest, "/open_count").unwrap_or(0);
                    let resolved = value_i64_at(latest, "/resolved_count").unwrap_or(0);
                    let regressed = value_i64_at(latest, "/regressed_count").unwrap_or(0);
                    text.push_str(&format!(
                        "\nLatest {kind}: {open} open, {resolved} resolved, {regressed} regressed."
                    ));
                }
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "quality_freshness" | "freshness" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                let mut result = self
                    .client
                    .graph_quality_freshness(scope.workspace_id, scope.project_id)
                    .await?;
                let analyses = array_len_for_any_key(&result, &["analyses"]);
                let recommendations = freshness_recommendations(&result);
                attach_recommendations(&mut result, &recommendations);

                let mut text = format!("Code Health freshness returned {} analyses.", analyses);
                if let Some(graph_version) = result.get("graph_version").and_then(|v| v.as_str()) {
                    text.push_str(&format!("\nGraph version: {graph_version}."));
                }
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "quality_snapshot" | "record_quality_snapshot" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                let mut result = self
                    .client
                    .graph_quality_snapshot(scope.workspace_id, scope.project_id)
                    .await?;
                let recommendations = vec![
                    "Re-run graph(action=\"quality_trends\") and graph(action=\"quality_history\") to verify the saved snapshot is visible."
                        .to_string(),
                    "Use the saved counts to create a small remediation plan or tickets for non-zero findings."
                        .to_string(),
                ];
                attach_recommendations(&mut result, &recommendations);
                let mut text = "Recorded Code Health quality snapshot.".to_string();
                push_recommendations(&mut text, &recommendations);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "contradictions" => {
                let node_id = input
                    .node_id
                    .as_ref()
                    .and_then(|s| Uuid::parse_str(s).ok());
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_contradictions(node_id, scope.workspace_id, scope.project_id, input.limit)
                    .await?;
                let text = format_contradictions_text(&result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "resolve_contradiction" => {
                let relation_id = input
                    .relation_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::Validation(
                            "relation_id (UUID) is required for resolve_contradiction".to_string(),
                        )
                    })
                    .and_then(|s| {
                        Uuid::parse_str(s).map_err(|_| {
                            Error::Validation("relation_id must be a valid UUID".to_string())
                        })
                    })?;
                let resolution = input
                    .resolution
                    .as_deref()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if !matches!(
                    resolution.as_str(),
                    "supersede_older" | "supersede_newer" | "dismiss"
                ) {
                    return Err(Error::Validation(
                        "resolution is required for resolve_contradiction and must be one of: supersede_older, supersede_newer, dismiss".to_string(),
                    ));
                }
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_resolve_contradiction(
                        scope.workspace_id,
                        scope.project_id,
                        relation_id,
                        &resolution,
                        input.reason.as_deref(),
                        input.trigger_drift_scan,
                    )
                    .await?;
                let text = format_resolve_contradiction_text(&result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "code_drift" => {
                // Knowledge<->code drift: code that still references retired knowledge.
                let node_id = input
                    .node_id
                    .as_ref()
                    .and_then(|s| Uuid::parse_str(s).ok());
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_code_drift(
                        node_id,
                        scope.workspace_id,
                        scope.project_id,
                        input.refresh.unwrap_or(false),
                        input.limit,
                    )
                    .await?;
                let text = format_code_drift_text(&result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "resolve_drift" => {
                let finding_id = input
                    .finding_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::Validation(
                            "finding_id (UUID) is required for resolve_drift".to_string(),
                        )
                    })
                    .and_then(|s| {
                        Uuid::parse_str(s).map_err(|_| {
                            Error::Validation("finding_id must be a valid UUID".to_string())
                        })
                    })?;
                let status =
                    resolve_drift_status(input.status.as_deref(), input.resolution.as_deref())?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let result = self
                    .client
                    .graph_resolve_drift(scope.workspace_id, scope.project_id, finding_id, status)
                    .await?;
                let text = format_resolve_drift_text(&result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "decisions" => {
                if input.node_id.is_none() && input.target_id.is_none() {
                    return Err(Error::Validation(
                        "decisions needs node_id (a knowledge node) or target_id (code: a function, type or constant id, or a file path)".to_string(),
                    ));
                }
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let knowledge_node = input.node_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());
                let (text, result) = match (knowledge_node, input.target_id.as_deref().or(input.node_id.as_deref())) {
                    // A knowledge node: the decisions related to it.
                    (Some(node_id), _) if input.target_id.is_none() => {
                        let params = GraphRelatedParams {
                            node_id,
                            workspace_id: scope.workspace_id,
                            project_id: scope.project_id,
                            max_depth: input.max_depth,
                            relation_types: Some(vec!["decision".to_string()]),
                        };
                        let result = self.client.graph_related(params).await?;
                        (render_related_decisions(&result), result)
                    }
                    // Code (a function, type or constant id, or a file path): the decisions,
                    // lessons and constraints that refer to it, with its tasks and docs.
                    (_, Some(target)) => {
                        let project_id = scope.project_id.ok_or_else(|| {
                            Error::Validation(
                                "project_id is required for the decisions about code".to_string(),
                            )
                        })?;
                        let result = self
                            .client
                            .graph_code_knowledge(
                                project_id,
                                scope.workspace_id,
                                target,
                                &["decision", "lesson", "constraint"],
                                None,
                            )
                            .await?;
                        (render_code_knowledge(&result), result)
                    }
                    _ => {
                        return Err(Error::Validation(
                            "decisions needs node_id (a knowledge node) or target_id (code: a function, type or constant id, or a file path)".to_string(),
                        ))
                    }
                };
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "usages" => {
                let target_id = input.target_id.ok_or_else(|| {
                    Error::Validation(
                        "target_id is required for usages (component/type/function name)".to_string(),
                    )
                })?;
                let target_type = normalize_usages_target_type(input.target_type, &target_id);
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;

                // Up to the API's maximum unless the caller asks for fewer.
                let limit = input
                    .limit
                    .unwrap_or(mcp_client::GRAPH_USAGES_MAX_LIMIT)
                    .clamp(1, mcp_client::GRAPH_USAGES_MAX_LIMIT);
                let result = self
                    .client
                    .graph_usages(&target_id, &target_type, scope.project_id, Some(limit))
                    .await?;

                let usages_count = result
                    .get("usages")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);

                // The API's `total_count` is the number of rows it returned:
                // a full page is no total, the list may be longer.
                let full_page = usages_count as i64 >= limit;
                let counted = if full_page {
                    format!("at least {usages_count}")
                } else {
                    usages_count.to_string()
                };
                let what = if target_type == "any" {
                    format!("\"{target_id}\"")
                } else {
                    format!("{target_type} \"{target_id}\"")
                };
                let mut text = format!(
                    "Found {counted} usages of {what}; each row is the element that uses it, at the line where that element is defined, not the line of the use."
                );
                if full_page {
                    text.push_str(&format!(
                        " The graph returns at most {limit} at a time, so the list may be longer."
                    ));
                }
                text.push_str("\n\n");

                // Every row returned is listed: what is fetched is shown.
                if let Some(usages_arr) = result.get("usages").and_then(|v| v.as_array()) {
                    for (i, usage) in usages_arr.iter().enumerate() {
                        text.push_str(&format!("{}. {}\n", i + 1, usage_row(usage)));
                    }
                }

                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "lineage" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "entity_id": input.entity_id,
                    "query": input.query.or(input.target_id),
                    "kind": input.kind,
                    "max_depth": input.max_depth,
                });
                let result: Value = self.client.post("/graph/lineage", body).await?;
                let total = result.get("total_items").and_then(Value::as_u64).unwrap_or(0);
                let warnings = result
                    .get("drift_warnings")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let mut text = format!(
                    "Feature lineage: {} linked artifact(s), {} drift warning(s).",
                    total, warnings
                );
                if let Some(arr) = result.get("drift_warnings").and_then(Value::as_array) {
                    for w in arr.iter().take(5) {
                        if let Some(msg) = w.get("message").and_then(Value::as_str) {
                            text.push_str(&format!("\n- [DRIFT] {}", msg));
                        }
                    }
                }
                let staged: Vec<&Value> = result
                    .get("stages")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flat_map(|stages| stages.values())
                    .filter_map(Value::as_array)
                    .flatten()
                    .collect();
                push_linked_entities(&mut text, &staged, "title");
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "meeting_brief" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "meeting_id": input.meeting_id,
                    "calendar_event_id": input.calendar_event_id,
                    "title": input.title.or(input.query),
                    "attendees": input.attendees.unwrap_or_default(),
                    "agenda": input.agenda,
                });
                let result: Value = self.client.post("/graph/meeting-brief", body).await?;
                let text = result
                    .get("rendered_brief")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| "Pre-meeting brief generated.".to_string());
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "universal_impact" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "entity_id": input.entity_id,
                    "target_id": input.target_id,
                    "target_kind": input.target_kind.or(input.kind),
                    "query": input.query,
                    "max_depth": input.max_depth,
                    "direction": input.direction,
                    "include_code": input.include_code.unwrap_or(true),
                    "include_linked_workspaces": input.include_linked_workspaces.unwrap_or(false),
                });
                let result: Value = self.client.post("/graph/universal-impact", body).await?;
                let risk = result
                    .get("risk_level")
                    .and_then(Value::as_str)
                    .unwrap_or("low");
                let total = result
                    .get("total_impacted")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let anomalies = result
                    .get("active_anomalies")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let cross_ws = result
                    .get("cross_workspace_impacts")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let mut text = format!(
                    "Universal impact: risk={}, {} impacted ({} cross-workspace), {} active anomaly(ies).",
                    risk, total, cross_ws, anomalies
                );
                if let Some(arr) = result.get("active_anomalies").and_then(Value::as_array) {
                    for a in arr.iter().take(5) {
                        if let Some(s) = a.as_str() {
                            text.push_str(&format!("\n- [ANOMALY] {}", s));
                        }
                    }
                }
                let nodes: Vec<&Value> = ["nodes", "cross_workspace_impacts"]
                    .iter()
                    .filter_map(|key| result.get(*key).and_then(Value::as_array))
                    .flatten()
                    .collect();
                push_linked_entities(&mut text, &nodes, "name");
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "entity_search" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "query": input.query.or(input.target_id),
                    "kind": input.kind,
                    "status": input.status,
                    "limit": input.limit,
                });
                let result: Value = self.client.post("/graph/entities/search", body).await?;
                let count = result.get("count").and_then(Value::as_u64).unwrap_or(0);
                let mut text = format!("Found {} canonical entity(ies).", count);
                if let Some(arr) = result.get("entities").and_then(Value::as_array) {
                    for e in arr.iter().take(10) {
                        let k = e.get("kind").and_then(Value::as_str).unwrap_or("entity");
                        let n = e.get("canonical_name").and_then(Value::as_str).unwrap_or("");
                        let st = e.get("status").and_then(Value::as_str).unwrap_or("active");
                        text.push_str(&format!("\n- [{}] {} ({})", k, n, st));
                    }
                }
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "cross_project" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "max_edges": input.limit,
                });
                let result: Value = self.client.post("/graph/cross-project", body).await?;
                let summary = result.get("summary");
                let total_projects = summary
                    .and_then(|s| s.get("total_projects"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let connected = summary
                    .and_then(|s| s.get("connected_projects"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let total_edges = summary
                    .and_then(|s| s.get("total_edges"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut text = format!(
                    "Cross-project graph: {} project(s), {} connected, {} link(s).",
                    total_projects, connected, total_edges
                );
                if let Some(arr) = result.get("edges").and_then(Value::as_array) {
                    for edge in arr.iter().take(10) {
                        let from = edge
                            .get("from_project_name")
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let to = edge
                            .get("to_project_name")
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let sig = edge
                            .get("signal")
                            .and_then(Value::as_str)
                            .unwrap_or("link");
                        let w = edge.get("weight").and_then(Value::as_u64).unwrap_or(1);
                        text.push_str(&format!("\n- {} <-> {} [{} | weight={}]", from, to, sig, w));
                    }
                }
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "health_digest" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "drift_limit": input.limit,
                    "hotspot_limit": input.limit,
                    "contradiction_limit": input.limit,
                });
                let result: Value = self.client.post("/graph/health-digest", body).await?;
                let text = format_health_digest_text(&result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "pr_brief" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let project_id = scope.project_id.ok_or_else(|| {
                    Error::Validation("project_id is required for pr_brief".to_string())
                })?;
                let mut changed_files: Vec<String> = input
                    .changed_files
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| f.trim().to_string())
                    .filter(|f| !f.is_empty())
                    .collect();
                if changed_files.is_empty() {
                    if let Some(raw) = input.target_id.as_deref().or(input.query.as_deref()) {
                        changed_files = raw
                            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .collect();
                    }
                }
                if changed_files.is_empty() {
                    return Err(Error::Validation(
                        "changed_files (or target_id/query file list) is required for pr_brief"
                            .to_string(),
                    ));
                }
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": project_id,
                    "changed_files": changed_files,
                    "title": input.title,
                    "pull_number": input.pull_number,
                });
                let result: Value = self.client.post("/graph/pr-brief", body).await?;
                let mut text = result
                    .get("summary_markdown")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        let risk = result
                            .get("risk_level")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let deps = result
                            .get("downstream_dependents_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        format!(
                            "Graph PR brief: risk={risk}, downstream_dependents={deps}."
                        )
                    });
                push_pr_dependents(&mut text, &result);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "hotspots" => {
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "limit": input.limit,
                });
                let result: Value = self.client.post("/graph/hotspots", body).await?;
                let summary = result
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("Risk-weighted code & knowledge hotspots computed.");
                let mut text = summary.to_string();
                if let Some(arr) = result.get("hotspots").and_then(Value::as_array) {
                    for h in arr.iter().take(10) {
                        let tier = h
                            .get("risk_tier")
                            .and_then(Value::as_str)
                            .unwrap_or("medium");
                        let score = h.get("risk_score").and_then(Value::as_f64).unwrap_or(0.0);
                        let fp = h.get("file_path").and_then(Value::as_str).unwrap_or("?");
                        let proj = h.get("project_name").and_then(Value::as_str).unwrap_or("");
                        let reasons = h
                            .get("reasons")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(" · ")
                            })
                            .unwrap_or_default();
                        text.push_str(&format!(
                            "\n- [{tier} {score:.1}] `{fp}` ({proj}) — {reasons}"
                        ));
                    }
                }
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note.as_deref() {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "entity_upsert" => {
                let kind = input.kind.ok_or_else(|| {
                    Error::Validation("kind is required for entity_upsert".to_string())
                })?;
                let canonical_name = input.canonical_name.ok_or_else(|| {
                    Error::Validation("canonical_name is required for entity_upsert".to_string())
                })?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let mut body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "kind": kind,
                    "canonical_name": canonical_name,
                    "aliases": input.aliases.unwrap_or_default(),
                    "external_refs": input.external_refs,
                    "attributes": input.attributes,
                    "status": input.status,
                });
                // The caller's visibility, else personal mode's default; an
                // unstated team upsert leaves it to the API.
                let state = self.session.state().await;
                if let Some(is_personal) = crate::domains::account_mode::stated_or_personal_default(
                    state.active_execution_mode,
                    input.is_personal,
                    state.team_context_degraded,
                ) {
                    body["is_personal"] = Value::Bool(is_personal);
                }
                let result: Value = self.client.post("/graph/entities", body).await?;
                let id = result.get("id").and_then(Value::as_str).unwrap_or("unknown");
                Ok(ToolResult::with_structured(
                    format!("Upserted canonical entity ({id})."),
                    result,
                ))
            }
            "relation_upsert" => {
                let from_entity_id = input.from_entity_id.ok_or_else(|| {
                    Error::Validation("from_entity_id is required for relation_upsert".to_string())
                })?;
                let to_entity_id = input.to_entity_id.ok_or_else(|| {
                    Error::Validation("to_entity_id is required for relation_upsert".to_string())
                })?;
                let relation_type = input.relation_type.ok_or_else(|| {
                    Error::Validation("relation_type is required for relation_upsert".to_string())
                })?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "from_entity_id": from_entity_id,
                    "to_entity_id": to_entity_id,
                    "relation_type": relation_type,
                    "evidence_quote": input.evidence_quote,
                });
                let result: Value = self.client.post("/graph/entities/relations", body).await?;
                Ok(ToolResult::with_structured(
                    format!("Upserted entity relation ({relation_type})."),
                    result,
                ))
            }
            "event_ingest" => {
                let entity_id = input.entity_id.ok_or_else(|| {
                    Error::Validation("entity_id is required for event_ingest".to_string())
                })?;
                let event_type = input.event_type.ok_or_else(|| {
                    Error::Validation("event_type is required for event_ingest".to_string())
                })?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "entity_id": entity_id,
                    "event_type": event_type,
                    "severity": input.severity,
                    "payload": input.payload,
                    "metric_name": input.metric_name,
                    "metric_value": input.metric_value,
                    "idempotency_key": input.idempotency_key,
                });
                let result: Value = self.client.post("/graph/entities/events", body).await?;
                let triggered = result
                    .get("triggered_anomalies")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let materialized = result
                    .get("materialized_edges")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Ok(ToolResult::with_structured(
                    format!(
                        "Ingested event '{event_type}': {triggered} anomaly rule(s) triggered, {materialized} edge(s) materialized."
                    ),
                    result,
                ))
            }
            "install_domain_pack" => {
                let domain_pack = input.domain_pack.ok_or_else(|| {
                    Error::Validation(
                        "domain_pack is required for install_domain_pack".to_string(),
                    )
                })?;
                let scope = resolve_read_scope(
                    &self.client,
                    self.session.as_ref(),
                    input.workspace_id.as_deref(),
                    input.project_id.as_deref(),
                )
                .await?;
                let body = json!({
                    "workspace_id": scope.workspace_id,
                    "project_id": scope.project_id,
                    "domain_pack": domain_pack,
                });
                let result: Value = self.client.post("/graph/entities/domain-packs", body).await?;
                let installed = result
                    .get("installed_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Ok(ToolResult::with_structured(
                    format!("Installed domain pack '{domain_pack}' ({installed} schemas)."),
                    result,
                ))
            }
            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available actions: related, dependencies, impact, ingest, outbox_status, outbox_canary, call_path, path, circular_dependencies, unused_code, complexity_metrics, quality_trends, quality_history, quality_freshness, quality_snapshot, contradictions, code_drift, decisions, usages, lineage, meeting_brief, universal_impact, entity_search, cross_project, health_digest, pr_brief, hotspots, resolve_contradiction, resolve_drift, entity_upsert, relation_upsert, event_ingest, install_domain_pack.",
                input.action
            ))),
        }
    }
}

/// A graph target_type is one of module, function, type or variable, or a
/// spelling the client reads as one (file, path, var, const) (#374).
fn check_graph_target_type(target_type: &str) -> Result<()> {
    const READ: &[&str] = &[
        "module", "file", "path", "function", "type", "variable", "var", "const",
    ];
    let typed = target_type.trim();
    if typed.is_empty() || READ.contains(&typed.to_ascii_lowercase().as_str()) {
        return Ok(());
    }
    Err(Error::Validation(format!(
        "target_type \"{typed}\" is not one of: module, function, type, variable."
    )))
}

/// The analyses whose empty answer means nothing until the graph is built.
const GRAPH_ANALYSES: &[&str] = &[
    "dependencies",
    "deps",
    "impact",
    "usages",
    "call_path",
    "path",
    "circular_dependencies",
    "unused_code",
    "complexity_metrics",
    "complexity",
];

/// What an analysis says while the project's code graph is not built;
/// `state` is what the graph status said ("status: empty, 0 nodes").
fn graph_not_built_text(state: &str) -> String {
    format!(
        "[GRAPH NOT BUILT] This project's code graph is not built yet ({state}), so this analysis found nothing because there is nothing to search, not because the code has no dependencies, usages, cycles or unused code. Do not treat it as low risk. Start the build with graph(action=\"ingest\") and run the analysis again once it is built (a first build can take several minutes after indexing)."
    )
}

/// What an analysis says while the project's graph is being built (#467):
/// the API answers {"graph_building": true} instead of analysing a
/// half-written graph, which said "No circular dependencies found" for a repo
/// with a cycle.
fn graph_building_text() -> String {
    "[GRAPH BUILDING] This project's code graph is being built right now, so this analysis has no answer yet. It is not a finding that there are no dependencies, usages, cycles or unused code. Run it again in a few seconds.".to_string()
}

/// What an analysis says while its job is still running (#467): the API
/// answers the first call with an empty, in-progress result, which read
/// "No circular dependencies found" for a repo with a cycle.
fn analysis_running_text(analysis: &str) -> String {
    format!(
        "[ANALYSIS RUNNING] The {analysis} analysis is running now, so this answer has no findings yet. It is not a finding that there are none. Ask again in a few seconds."
    )
}

/// Whether the API answered with a quality analysis whose job is still
/// running.
fn reports_analysis_running(result: &ToolResult) -> bool {
    result
        .structured_content
        .as_ref()
        .and_then(|value| value.get("analysis_status"))
        .and_then(|status| status.get("state"))
        .and_then(Value::as_str)
        == Some("in_progress")
}

/// Whether the API answered that the project's graph is being built.
fn reports_graph_building(result: &ToolResult) -> bool {
    result
        .structured_content
        .as_ref()
        .and_then(|value| value.get("graph_building"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// The graph state an analysis answer gives when the API says the project's
/// graph is not built (`graph_built: false`, "status: empty"); `None` when it
/// doesn't say so.
fn reports_graph_not_built(result: &ToolResult) -> Option<String> {
    let structured = result.structured_content.as_ref()?;
    if structured.get("graph_built").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let state = structured
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("empty");
    Some(format!("status: {state}"))
}

/// Whether an analysis answer says it found nothing, in the formatter's own
/// words.
fn reports_nothing(result: &ToolResult) -> bool {
    const NOTHING: &[&str] = &[
        "Found 0 dependencies and 0 reverse dependencies",
        "directly affected: 0\n",
        "Found 0 usages",
        "No call path found from",
        "No path links these items",
        "No circular dependencies found",
        "No unused code detected",
        "Complexity metrics: 0 complex functions, 0 long functions",
        "Complexity metrics: 0 complex functions and 0 long functions",
    ];
    result.content.iter().any(|item| match item {
        mcp_types::tool::ContentItem::Text { text } => {
            NOTHING.iter().any(|phrase| text.contains(phrase))
        }
        _ => false,
    })
}

/// "status: empty, 0 nodes" when the graph status says the graph is not
/// built (or is still building, or holds no nodes); `None` when it is ready.
pub(crate) fn graph_not_ready(status: &Value) -> Option<String> {
    let state = status
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let nodes = status.get("node_count").and_then(Value::as_i64);
    let ready = matches!(state, "completed" | "ready" | "complete" | "built");
    if ready && nodes.is_none_or(|nodes| nodes > 0) {
        return None;
    }
    Some(match nodes {
        Some(nodes) => format!("status: {state}, {nodes} nodes"),
        None => format!("status: {state}"),
    })
}

/// The API's answer for a target the project's graph does not hold
/// (mcp-server#424); before the graph is built every target gets it.
pub(crate) fn error_says_target_not_in_graph(error: &Error) -> bool {
    matches!(error, Error::Http { status: 404, message, .. }
        if message.contains("is not in this project's code graph"))
}

impl GraphTool {
    /// What the graph's status says when the project's graph is not built
    /// ("status: empty, 0 nodes"); `None` when it is, or when that cannot be
    /// told. The graph's own status, not Code Health freshness: freshness
    /// reported a timestamped version for a project whose graph was still
    /// empty (#370 retest).
    async fn graph_not_built_state(
        &self,
        workspace_id: Option<&str>,
        project_id: Option<&str>,
    ) -> Option<String> {
        let scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            workspace_id,
            project_id,
        )
        .await
        .ok()?;
        self.client
            .graph_status(scope.project_id)
            .await
            .ok()
            .and_then(|status| graph_not_ready(&status))
    }
}

impl GraphTool {
    async fn execute_one(&self, input: GraphInput) -> Result<ToolResult> {
        let action = input.action.to_ascii_lowercase();
        let (raw_workspace, raw_project) = (input.workspace_id.clone(), input.project_id.clone());
        let is_analysis = GRAPH_ANALYSES.contains(&action.as_str());
        let result = match self.execute_action(input).await {
            Ok(result) => result,
            // "not in this project's code graph … Check the spelling" for a
            // graph that is not built yet: say that first (#472).
            Err(error) if is_analysis && error_says_target_not_in_graph(&error) => {
                return match self
                    .graph_not_built_state(raw_workspace.as_deref(), raw_project.as_deref())
                    .await
                {
                    Some(state) => Ok(ToolResult::with_structured(
                        graph_not_built_text(&state),
                        serde_json::json!({"graph_built": false}),
                    )),
                    None => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        if is_analysis && reports_graph_building(&result) {
            return Ok(ToolResult::with_structured(
                graph_building_text(),
                result.structured_content.unwrap_or(Value::Null),
            ));
        }
        // The analysis answer itself says the graph is not built. Asked a
        // moment later, the graph's status could already read built, and
        // "No unused code detected" stood for two unused modules (#484).
        if is_analysis {
            if let Some(state) = reports_graph_not_built(&result) {
                return Ok(ToolResult::with_structured(
                    graph_not_built_text(&state),
                    result.structured_content.unwrap_or(Value::Null),
                ));
            }
        }
        if is_analysis && reports_analysis_running(&result) && reports_nothing(&result) {
            return Ok(ToolResult::with_structured(
                analysis_running_text(&action),
                result.structured_content.unwrap_or(Value::Null),
            ));
        }
        if result.is_error || !is_analysis || !reports_nothing(&result) {
            return Ok(result);
        }
        // An analysis of a graph that was never built found nothing because
        // there is nothing to search: for minutes after setup it said "no
        // cycles", "0 usages" and "likely low-risk" (#370).
        let Some(state) = self
            .graph_not_built_state(raw_workspace.as_deref(), raw_project.as_deref())
            .await
        else {
            return Ok(result);
        };
        let mut structured = result.structured_content.unwrap_or(Value::Null);
        if let Some(object) = structured.as_object_mut() {
            object.insert("graph_built".to_string(), Value::Bool(false));
        }
        // "status: rebuilding" is a build in progress, not a graph to start.
        let text =
            if state.starts_with("status: building") || state.starts_with("status: rebuilding") {
                graph_building_text()
            } else {
                graph_not_built_text(&state)
            };
        Ok(ToolResult::with_structured(text, structured))
    }

    /// Reuse the complete single-file read, including graph readiness checks
    /// and caller-scoped caching. Poll in this task to retain the reader identity.
    async fn impact_files(&self, input: GraphInput, paths: Vec<String>) -> Result<ToolResult> {
        let total = paths.len();
        // Match the graph API's changed-file ceiling. Never truncate a batch.
        if total > 120 {
            return Err(Error::Validation("impact accepts up to 120 distinct files per call. Split changed_files into smaller groups.".into()));
        }
        let mut reads = stream::iter(paths)
            .map(|path| {
                let mut request = input.clone();
                request.file_path = Some(path.clone());
                async move { (path, self.execute_one(request).await) }
            })
            .buffered(4);
        let mut sections = Vec::with_capacity(total);
        let mut impacts = Vec::with_capacity(total);
        let mut failed = 0;
        let mut first_error = None;
        while let Some((path, outcome)) = reads.next().await {
            match outcome {
                Ok(result) => {
                    let body = result
                        .content
                        .into_iter()
                        .filter_map(|item| match item {
                            mcp_types::tool::ContentItem::Text { text } => Some(text),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Normal impact text already names the path. Graph readiness
                    // notices do not, so label those when several files share one.
                    sections.push(if body.contains(&path) {
                        body
                    } else {
                        format!("{path}\n{body}")
                    });
                    impacts.push(json!({"file_path": path, "impact": result.structured_content}));
                }
                Err(error) => {
                    failed += 1;
                    sections.push(format!("{path}\nImpact unavailable: {error}"));
                    impacts.push(json!({"file_path": path, "error": error.to_string()}));
                    first_error.get_or_insert(error);
                }
            }
        }
        // Preserve the normal error (e.g. authentication) when nothing succeeded.
        if let Some(error) = first_error.filter(|_| failed == total) {
            return Err(error);
        }
        Ok(ToolResult::with_structured(
            format!(
                "Impact for {total} files ({failed} failed)\n\n{}",
                sections.join("\n\n")
            ),
            json!({"impacts": impacts, "failed": failed}),
        ))
    }
}

#[async_trait]
impl ToolHandler for GraphTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: GraphInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        let mut files = input.take_impact_files();
        if files.len() > 1 {
            return self.impact_files(input, files).await;
        }
        if let Some(file) = files.pop() {
            input.file_path = Some(file);
        }
        self.execute_one(input).await
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "graph".to_string(),
            title: "Code Graph Analysis".to_string(),
            description: "Code, knowledge, and entity-spine graph analysis & mutations (prefer read-only `graph_read` for queries). NOT for searching code by content/keywords (use the 'search' tool). Read actions: dependencies, impact (blast radius, covering tests, co-change peers, owners, drift), call_path, usages, related, path, decisions, hotspots (risk-weighted refactoring priorities), pr_brief (PR blast radius, co-changes, reviewers), health_digest (drift, contradictions, quality), code_drift (retired values still in code), contradictions, cross_project (cross-repo contracts), lineage, meeting_brief, universal_impact, entity_search, circular_dependencies, unused_code, complexity_metrics, quality_trends, quality_history, quality_freshness. Write actions: ingest, quality_snapshot, resolve_contradiction (supersede_older|supersede_newer|dismiss), resolve_drift (resolve|dismiss), entity_upsert, relation_upsert, event_ingest, install_domain_pack, outbox_status, outbox_canary.".to_string(),
            category: ToolCategory::Graph,
            // The unified surface includes ingest, outbox canary, and
            // quality_snapshot actions. Dedicated query-only graph tools remain
            // read-only, but this mixed action router must use the worst-case
            // write annotation.
            annotations: ToolAnnotations::write(),
            is_pro: false,
            required_tier: Some("lite".to_string()),
        })
    }

    fn input_schema(&self) -> Value {
        let all_actions = &[
            "related",
            "dependencies",
            "impact",
            "ingest",
            "outbox_status",
            "outbox_canary",
            "call_path",
            "path",
            "circular_dependencies",
            "unused_code",
            "complexity_metrics",
            "quality_trends",
            "quality_history",
            "quality_freshness",
            "quality_snapshot",
            "contradictions",
            "code_drift",
            "decisions",
            "usages",
            "lineage",
            "meeting_brief",
            "universal_impact",
            "entity_search",
            "cross_project",
            "health_digest",
            "pr_brief",
            "hotspots",
            "resolve_contradiction",
            "resolve_drift",
            "entity_upsert",
            "relation_upsert",
            "event_ingest",
            "install_domain_pack",
        ];

        SchemaBuilder::new()
            .description("Code graph and Code Health analysis")
            .string_enum("action", "Operation to perform", all_actions, true)
            // Common fields
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("max_depth", "Maximum traversal depth", false)
            .boolean(
                "include_transitive",
                "Include transitive dependencies",
                false,
            )
            .integer(
                "limit",
                "Maximum results/data points (for circular_dependencies/unused_code/complexity_metrics/quality_trends/quality_history/contradictions)",
                false,
            )
            .integer(
                "offset",
                "Offset for paginated quality metrics",
                false,
            )
            .string(
                "element_type",
                "Optional unused-code element type filter: Function, Type, Module, or Variable",
                false,
            )
            .string(
                "start_date",
                "quality_trends start (YYYY-MM-DD)",
                false,
            )
            .string(
                "end_date",
                "quality_trends end (YYYY-MM-DD)",
                false,
            )
            // Dependencies/Impact fields
            .string(
                "target_type",
                "Module, function, type or variable for dependencies/impact/call_path",
                false,
            )
            .string(
                "target_id",
                "File path or symbol ID for dependencies, impact, call_path or decisions",
                false,
            )
            // Impact specific
            .string(
                "file_path",
                "Repo-relative path for impact without target_id (module)",
                false,
            )
            .string(
                "element_name",
                "Impact name (default: target)",
                false,
            )
            .string(
                "change_type",
                "Impact change (modify_signature, delete, rename)",
                false,
            )
            // Related fields
            .uuid(
                "node_id",
                "Knowledge node UUID (for related/contradictions/decisions/code_drift)",
                false,
            )
            .boolean(
                "refresh",
                "For code_drift: recompute findings on demand before returning (default false)",
                false,
            )
            .string(
                "relation_types",
                "Relation types to filter (comma-separated, for related)",
                false,
            )
            // Ingest fields
            .boolean("wait", "Wait for ingest to complete (for ingest)", false)
            .string(
                "requested_tier",
                "Requested graph tier hint for outbox_canary",
                false,
            )
            .string(
                "idempotency_scope",
                "Optional idempotency scope for outbox_canary",
                false,
            )
            // Call path fields
            .string(
                "source_type",
                "Source type: 'function' (for call_path)",
                false,
            )
            .string(
                "source_id",
                "Source function identifier (for call_path)",
                false,
            )
            // Path fields
            .uuid("source_node_id", "Source node UUID (for path)", false)
            .uuid("target_node_id", "Target node UUID (for path)", false)
            // Entity Spine, Lineage, Pre-Meeting Brief, Business Ops & Universal Ripple fields
            .uuid("entity_id", "Canonical entity UUID (lineage, universal_impact, event_ingest)", false)
            .string("query", "Search or seed query (lineage, universal_impact, entity_search)", false)
            .string("kind", "Entity kind (okr, prd, design, feature, sku, warehouse, shipment, order, event, customer, etc.)", false)
            .string("target_kind", "Optional seed kind for universal_impact", false)
            .string("canonical_name", "Canonical entity name (entity_upsert)", false)
            .array("aliases", "Entity aliases (entity_upsert)", "string", false)
            .object("external_refs", "External refs e.g. file_path, figma_key, sku_code (entity_upsert)", false)
            .object("attributes", "Live entity state attributes (entity_upsert)", false)
            .boolean("is_personal", "entity_upsert: true only you see it, false the team does; omit for the default", false)
            .string("status", "Entity status: active, at_risk, blocked, archived; resolve_drift: resolved, dismissed (default), open", false)
            .uuid("from_entity_id", "Source entity UUID (relation_upsert)", false)
            .uuid("to_entity_id", "Target entity UUID (relation_upsert)", false)
            .string("relation_type", "Typed relation e.g. OWNS, IMPLEMENTED_BY, STOCKOUT_RISK, DELAYED_BY", false)
            .string("evidence_quote", "Supporting quote grounding a relation (relation_upsert)", false)
            .string("event_type", "Operational event type (event_ingest)", false)
            .string("metric_name", "Numeric metric name for anomaly rules (event_ingest)", false)
            .number("metric_value", "Numeric metric value (event_ingest)", false)
            .object("payload", "Operational event payload (event_ingest)", false)
            .string("severity", "Event severity: info, warning, high, critical (event_ingest)", false)
            .string("idempotency_key", "Idempotency key to deduplicate events (event_ingest)", false)
            .string("domain_pack", "Domain pack: product_design, ecommerce_inventory, logistics_supply_chain, events_field_ops, crm_revenue", false)
            .uuid("meeting_id", "Meeting session UUID (meeting_brief)", false)
            .uuid("calendar_event_id", "Calendar event UUID (meeting_brief)", false)
            .string("title", "Meeting title (meeting_brief)", false)
            .array("attendees", "Attendee names or emails (meeting_brief)", "string", false)
            .string("agenda", "Meeting agenda (meeting_brief)", false)
            .string("direction", "Traversal direction for universal_impact: downstream, upstream, or both", false)
            .boolean("include_code", "Bridge into code graph callers & cross-service edges (universal_impact)", false)
            .boolean("include_linked_workspaces", "Include ACL-checked linked workspaces (universal_impact)", false)
            .array("changed_files", "Repo paths (impact/pr_brief, max 120)", "string", false)
            .integer("pull_number", "Optional pull request number for header metadata (pr_brief)", false)
            .uuid("relation_id", "Contradiction relation UUID (resolve_contradiction)", false)
            .string("resolution", "Contradiction resolution: supersede_older, supersede_newer, or dismiss (resolve_contradiction); resolve or dismiss (resolve_drift)", false)
            .string("reason", "Optional reason for contradiction resolution (resolve_contradiction)", false)
            .boolean("trigger_drift_scan", "Whether to trigger an incremental code-drift scan after supersede (resolve_contradiction, default true)", false)
            .uuid("finding_id", "Code drift finding UUID (resolve_drift)", false)
            .build()
    }
}

/// Format enriched `graph_read(action="impact")` output including Wave 7-8
/// hotspot risk, open retired-decision code drift, co-change peers, owners,
/// covering tests, cross-service contracts, and linked team knowledge.
pub(crate) fn format_impact_analysis_text(target_id: &str, result: &Value) -> String {
    let directly_affected = result
        .get("directly_affected")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let affected_functions = result
        .get("affected_functions")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let affected_modules = result
        .get("affected_modules")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let risk_level = result
        .get("risk_level")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let mut text = format!(
        "Impact analysis for \"{}\":\n\
         Risk level: {}\n\
         directly affected: {}\n\
         affected modules: {}\n\
         affected functions: {}\n",
        target_id, risk_level, directly_affected, affected_modules, affected_functions
    );

    if let Some(score) = result.get("hotspot_risk_score").and_then(Value::as_f64) {
        let tier = result
            .get("hotspot_risk_tier")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("scored");
        text.push_str(&format!("Hotspot risk: {} ({:.0}/100)\n", tier, score));
    }
    text.push('\n');

    if let Some(drifts) = result.get("open_code_drift").and_then(Value::as_array) {
        if !drifts.is_empty() {
            text.push_str("Open retired-decision code drift:\n");
            for d in drifts.iter().take(5) {
                let line = d.get("line").and_then(Value::as_i64).unwrap_or(0);
                let old_val = d.get("old_value").and_then(Value::as_str).unwrap_or("");
                let new_val = d
                    .get("new_value")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let loc = if line > 0 {
                    format!("L{line}: ")
                } else {
                    String::new()
                };
                match new_val {
                    Some(nv) => text.push_str(&format!("- {loc}retired `{old_val}` -> `{nv}`\n")),
                    None => text.push_str(&format!("- {loc}retired `{old_val}`\n")),
                }
            }
            text.push('\n');
        }
    }

    if let Some(modules) = result.get("affected_modules").and_then(Value::as_array) {
        if !modules.is_empty() {
            text.push_str("Affected modules:\n");
            for (i, item) in modules.iter().take(10).enumerate() {
                let path = item.as_str().unwrap_or("Unknown");
                text.push_str(&format!("{}. {}\n", i + 1, path));
            }
        }
    }
    if let Some(functions) = result.get("affected_functions").and_then(Value::as_array) {
        if !functions.is_empty() {
            text.push_str("\nAffected functions:\n");
            for (i, item) in functions.iter().take(10).enumerate() {
                let name = item.as_str().unwrap_or("Unknown");
                text.push_str(&format!("{}. {}\n", i + 1, name));
            }
        }
    }

    if let Some(peers) = result.get("co_change_peers").and_then(Value::as_array) {
        if !peers.is_empty() {
            text.push_str("\nCo-change peers (CO_CHANGES_WITH):\n");
            for peer in peers.iter().take(5) {
                let path = peer
                    .get("file_path")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown");
                let count = peer
                    .get("co_change_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                text.push_str(&format!("- {} ({}x)\n", path, count));
            }
        }
    }

    if let Some(owners) = result.get("owners").and_then(Value::as_array) {
        let names: Vec<&str> = owners.iter().filter_map(Value::as_str).take(5).collect();
        if !names.is_empty() {
            text.push_str(&format!("\nOwners (OWNED_BY): {}\n", names.join(", ")));
        }
    }

    if let Some(tests) = result.get("covering_tests").and_then(Value::as_array) {
        let paths: Vec<&str> = tests.iter().filter_map(Value::as_str).take(5).collect();
        if !paths.is_empty() {
            text.push_str(&format!(
                "\nCovering tests (TESTED_BY): {}\n",
                paths.join(", ")
            ));
        }
    }

    if let Some(edges) = result.get("cross_service_edges").and_then(Value::as_array) {
        if !edges.is_empty() {
            text.push_str("\nCross-service edges:\n");
            for e in edges.iter().take(5) {
                let dir = e.get("direction").and_then(Value::as_str).unwrap_or("out");
                let call_type = e.get("call_type").and_then(Value::as_str).unwrap_or("http");
                let via = e.get("via").and_then(Value::as_str).unwrap_or("");
                let peer = e.get("peer_name").and_then(Value::as_str).unwrap_or("peer");
                let arrow = if dir == "in" { "<-" } else { "->" };
                if via.is_empty() {
                    text.push_str(&format!("- {} {} {} {}\n", dir, call_type, arrow, peer));
                } else {
                    text.push_str(&format!(
                        "- {} {}:{} {} {}\n",
                        dir, call_type, via, arrow, peer
                    ));
                }
            }
        }
    }

    if let Some(knowledge) = result.get("linked_knowledge").and_then(Value::as_array) {
        if !knowledge.is_empty() {
            text.push_str("\nWhy it is this way (team knowledge that refers to it):\n");
            for (i, item) in knowledge.iter().take(10).enumerate() {
                let node_type = item
                    .get("node_type")
                    .and_then(Value::as_str)
                    .unwrap_or("note");
                let summary = item.get("summary").and_then(Value::as_str).unwrap_or("");
                text.push_str(&format!("{}. [{}] {}\n", i + 1, node_type, summary));
            }
        }
    }

    text
}

/// Format `graph_read(action="health_digest")` output including highlights and
/// decision-prioritized active knowledge contradictions.
pub(crate) fn format_health_digest_text(result: &Value) -> String {
    let headline = result
        .get("headline")
        .and_then(Value::as_str)
        .unwrap_or("Graph & decision health digest generated.");
    let mut text = headline.to_string();
    if let Some(arr) = result.get("highlights").and_then(Value::as_array) {
        for h in arr.iter().take(6) {
            if let Some(s) = h.as_str() {
                text.push_str(&format!("\n- {}", s));
            }
        }
    }
    if let Some(conflicts) = result.get("active_contradictions") {
        let open_count = conflicts
            .get("open_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let hp_count = conflicts
            .get("high_priority_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if let Some(pairs) = conflicts.get("top_pairs").and_then(Value::as_array) {
            if !pairs.is_empty() {
                let hp_note = if hp_count > 0 {
                    format!(", {hp_count} decision/constraint/lesson priority")
                } else {
                    String::new()
                };
                text.push_str(&format!(
                    "\n\nActive contradictions ({open_count} open{hp_note}):"
                ));
                for pair in pairs.iter().take(5) {
                    let rel_id = pair
                        .get("relation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    let a_type = pair
                        .pointer("/node_a/node_type")
                        .and_then(Value::as_str)
                        .unwrap_or("node");
                    let a_sum = pair
                        .pointer("/node_a/summary")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let b_type = pair
                        .pointer("/node_b/node_type")
                        .and_then(Value::as_str)
                        .unwrap_or("node");
                    let b_sum = pair
                        .pointer("/node_b/summary")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    text.push_str(&format!(
                        "\n- [{a_type} vs {b_type}] \"{a_sum}\" vs \"{b_sum}\" (relation_id={rel_id})"
                    ));
                }
            }
        }
    }
    text
}

/// Format workspace-wide or single-node `graph_read(action="contradictions")` output
/// with decision/constraint/lesson priority, summaries, confidence, and `relation_id`s.
pub(crate) fn format_contradictions_text(result: &Value) -> String {
    let items: Option<&Vec<Value>> = result
        .get("contradictions")
        .and_then(Value::as_array)
        .or_else(|| result.as_array());
    let open_count = result
        .get("open_count")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| items.map_or(0, |v| v.len() as i64));
    let hp_count = result
        .get("high_priority_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let Some(list) = items.filter(|v| !v.is_empty()) else {
        if open_count > 0 {
            return format!("Found {open_count} active contradiction(s).");
        }
        return "No active knowledge contradictions found.".to_string();
    };

    let hp_note = if hp_count > 0 {
        format!(" ({hp_count} decision/constraint/lesson priority)")
    } else {
        String::new()
    };
    let mut text = format!(
        "Active knowledge contradictions: {open_count} open{hp_note} (showing {}):",
        list.len().min(15)
    );
    let mut has_relation_id = false;
    for item in list.iter().take(15) {
        if let Some(rel_id) = item.get("relation_id").and_then(Value::as_str) {
            has_relation_id = true;
            let hp_tag = if item
                .get("is_high_priority")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "[HIGH] "
            } else {
                ""
            };
            let a_type = item
                .get("node_a_type")
                .or_else(|| item.pointer("/node_a/node_type"))
                .and_then(Value::as_str)
                .unwrap_or("node");
            let a_sum = item
                .get("node_a_summary")
                .or_else(|| item.pointer("/node_a/summary"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let b_type = item
                .get("node_b_type")
                .or_else(|| item.pointer("/node_b/node_type"))
                .and_then(Value::as_str)
                .unwrap_or("node");
            let b_sum = item
                .get("node_b_summary")
                .or_else(|| item.pointer("/node_b/summary"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let strength = item
                .get("strength")
                .and_then(Value::as_f64)
                .map(|s| format!(", strength={s:.2}"))
                .unwrap_or_default();
            text.push_str(&format!(
                "\n- {hp_tag}[{a_type} vs {b_type}] \"{a_sum}\" vs \"{b_sum}\" (relation_id={rel_id}{strength})"
            ));
        } else {
            let nt = item
                .get("node_type")
                .and_then(Value::as_str)
                .unwrap_or("node");
            let summary = item
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("(no summary)");
            let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
            text.push_str(&format!("\n- [{nt}] {summary} (node_id={id})"));
        }
    }
    if has_relation_id {
        text.push_str(
            "\n\nResolve with: graph(action=\"resolve_contradiction\", relation_id=\"<id>\", resolution=\"supersede_older|supersede_newer|dismiss\")",
        );
    }
    text
}

/// Format `graph_read(action="code_drift")` output with true total open count,
/// file paths, lines, retired values, replacements, kinds, confidence, and finding IDs.
pub(crate) fn format_code_drift_text(result: &Value) -> String {
    let findings = result
        .get("findings")
        .or_else(|| result.get("items"))
        .or_else(|| result.get("drift"))
        .and_then(Value::as_array)
        .or_else(|| result.as_array());
    let total = result
        .get("total_count")
        .or_else(|| result.get("total"))
        .or_else(|| result.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| findings.map_or(0, |v| v.len() as u64));

    let Some(list) = findings.filter(|v| !v.is_empty()) else {
        if total > 0 {
            return format!("Found {total} stale code reference(s) to retired knowledge.");
        }
        return "No knowledge-code drift found.".to_string();
    };

    let shown = list.len().min(15);
    let mut text = format!(
        "Found {total} open stale code reference(s) to retired knowledge (showing {shown}):"
    );
    let mut has_finding_id = false;
    for item in list.iter().take(15) {
        let fp = item.get("file_path").and_then(Value::as_str).unwrap_or("?");
        let loc = item
            .get("line")
            .and_then(Value::as_i64)
            .filter(|l| *l > 0)
            .map_or_else(|| fp.to_string(), |l| format!("{fp}:{l}"));
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("symbol");
        let old_v = item.get("old_value").and_then(Value::as_str).unwrap_or("?");
        let replacement = item
            .get("new_value")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|nv| format!(" -> `{nv}`"))
            .unwrap_or_default();
        let conf = item
            .get("confidence")
            .and_then(Value::as_f64)
            .map(|c| format!(" (conf {:.0}%)", c * 100.0))
            .unwrap_or_default();
        let id_note = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| {
                has_finding_id = true;
                format!(" [id={id}]")
            })
            .unwrap_or_default();
        let summary = item
            .get("knowledge_summary")
            .or_else(|| item.get("decision_summary"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| format!(" — {s}"))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n- [{kind}] `{loc}`: retired `{old_v}`{replacement}{conf}{id_note}{summary}"
        ));
    }
    if has_finding_id {
        text.push_str(
            "\n\nDismiss false positive or mark fixed with: graph(action=\"resolve_drift\", finding_id=\"<id>\", status=\"dismissed|resolved\")",
        );
    }
    text
}

/// The values `graph(action="resolve_drift")` takes, for its refusals.
const RESOLVE_DRIFT_VALUES: &str =
    "resolution: resolve, dismiss; or status: resolved, dismissed, open";

/// The status `graph(action="resolve_drift")` records: from `resolution`
/// (`resolve|dismiss`, the words the tool description uses) or `status`
/// (`resolved|dismissed|open`, the API's words). Neither given records
/// `dismissed`, the documented default (CHANGELOG 1.0.10x). A value outside
/// these, or the two disagreeing, is refused rather than guessed: a guess
/// would record a fixed finding as a false positive, or the reverse
/// (ticket 71d7a561).
pub(crate) fn resolve_drift_status(
    status: Option<&str>,
    resolution: Option<&str>,
) -> Result<&'static str> {
    let given = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_ascii_lowercase)
    };
    let from_status = match given(status) {
        None => None,
        Some(v) => Some(match v.as_str() {
            "resolved" => "resolved",
            "dismissed" => "dismissed",
            "open" => "open",
            _ => {
                return Err(Error::Validation(format!(
                    "status \"{v}\" is not a resolve_drift value. Use {RESOLVE_DRIFT_VALUES}."
                )))
            }
        }),
    };
    let from_resolution = match given(resolution) {
        None => None,
        Some(v) => Some(match v.as_str() {
            "resolve" => "resolved",
            "dismiss" => "dismissed",
            _ => {
                return Err(Error::Validation(format!(
                    "resolution \"{v}\" is not a resolve_drift value. Use {RESOLVE_DRIFT_VALUES}."
                )))
            }
        }),
    };
    match (from_status, from_resolution) {
        (Some(s), Some(r)) if s != r => Err(Error::Validation(format!(
            "status \"{s}\" and resolution \"{}\" disagree for resolve_drift. Pass one of them: {RESOLVE_DRIFT_VALUES}.",
            given(resolution).unwrap_or_default()
        ))),
        (Some(s), _) | (None, Some(s)) => Ok(s),
        (None, None) => Ok("dismissed"),
    }
}

/// Format `graph(action="resolve_drift")` confirmation output.
pub(crate) fn format_resolve_drift_text(result: &Value) -> String {
    let finding_id = result
        .get("finding_id")
        .or_else(|| result.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("updated");
    let fp = result.get("file_path").and_then(Value::as_str);
    let line = result
        .get("line")
        .and_then(Value::as_i64)
        .filter(|l| *l > 0);
    let old_v = result.get("old_value").and_then(Value::as_str);
    match (fp, old_v) {
        (Some(path), Some(old)) => {
            let loc = line.map_or_else(|| path.to_string(), |l| format!("{path}:{l}"));
            format!("Marked code drift finding {finding_id} as {status} (`{old}` at `{loc}`).")
        }
        _ => format!("Marked code drift finding {finding_id} as {status}."),
    }
}

/// Format `graph(action="resolve_contradiction")` confirmation output.
pub(crate) fn format_resolve_contradiction_text(result: &Value) -> String {
    let action = result
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("resolved");
    let rel_id = result
        .get("relation_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    if action == "dismiss" {
        return format!("Dismissed contradiction relation {rel_id}.");
    }
    let superseded = result
        .get("superseded_node_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let retained = result
        .get("retained_node_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let stamped = result
        .get("stamped_event_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let drift_note = if result
        .get("drift_scan_triggered")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        " Incremental code-drift scan queued."
    } else {
        ""
    };
    format!(
        "Resolved contradiction {rel_id} ({action}): superseded {superseded}, retained {retained}, stamped {stamped} source event(s).{drift_note}"
    )
}

/// Register all graph tools.
pub fn register_graph_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) {
    // Snapshot the atlas layer so every cache-aware tool can route
    // through the regional warm cache:
    //   - GraphTool / GraphImpactTool — variable-length relationship storage via
    //     SubgraphSnapshot (15-min TTL)
    //   - GraphDependenciesTool — highest-volume endpoint via
    //     DependencyResult (2-min TTL, agentic-burst pattern)
    //   - GraphRelatedTool — same agentic-burst shape via
    //     RelatedNodes (2-min TTL)
    let atlas_layer = registry.atlas_layer().clone();
    let acceleration_layer = registry.acceleration_layer().clone();
    registry.register(
        "graph",
        Arc::new(GraphTool::with_session_atlas_and_acceleration(
            client.clone(),
            session.clone(),
            atlas_layer.clone(),
            acceleration_layer.clone(),
        )),
    );
    registry.register(
        "graph_related",
        Arc::new(GraphRelatedTool::with_session_atlas_and_acceleration(
            client.clone(),
            session.clone(),
            atlas_layer.clone(),
            acceleration_layer.clone(),
        )),
    );
    registry.register(
        "graph_dependencies",
        Arc::new(GraphDependenciesTool::with_session_atlas_and_acceleration(
            client.clone(),
            session.clone(),
            atlas_layer.clone(),
            acceleration_layer.clone(),
        )),
    );
    registry.register(
        "graph_impact",
        Arc::new(GraphImpactTool::with_session_atlas_and_acceleration(
            client.clone(),
            session,
            atlas_layer,
            acceleration_layer,
        )),
    );
}

/// The most rows these answers name in the text.
const NAMED_ROWS: usize = 25;

fn push_more(text: &mut String, total: usize) {
    if total > NAMED_ROWS {
        text.push_str(&format!("\n... and {} more", total - NAMED_ROWS));
    }
}

/// What depends on the target. The text gave their number only, and most
/// clients are sent the text alone.
fn push_reverse_dependencies(text: &mut String, result: &Value) {
    let Some(rows) = result
        .get("reverse_dependencies")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    else {
        return;
    };
    text.push_str("\nReverse dependencies (what uses it):");
    for row in rows.iter().take(NAMED_ROWS) {
        let node = row.get("node").unwrap_or(row);
        let field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| node.get(*key).and_then(Value::as_str))
                .map(crate::domains::display_title::one_line)
        };
        let name = field(&["name", "id"]).unwrap_or_else(|| "Unknown".to_string());
        text.push_str(&format!("\n- {name}"));
        if let Some(path) = field(&["file_path", "path"]).filter(|path| *path != name) {
            text.push_str(&format!(" in {path}"));
        }
    }
    push_more(text, rows.len());
    text.push('\n');
}

/// The entities an answer counts, one a line.
fn push_linked_entities(text: &mut String, rows: &[&Value], name_key: &str) {
    for row in rows.iter().take(NAMED_ROWS) {
        let field = |key: &str| row.get(key).and_then(Value::as_str);
        let name = field(name_key)
            .or_else(|| field("name"))
            .or_else(|| field("title"))
            .or_else(|| field("id"))
            .unwrap_or("(unnamed)");
        text.push_str(&format!(
            "\n- [{}] {}",
            crate::domains::display_title::one_line(field("kind").unwrap_or("entity")),
            crate::domains::display_title::one_line(name)
        ));
        if let Some(status) = field("status") {
            text.push_str(&format!(
                " ({})",
                crate::domains::display_title::one_line(status)
            ));
        }
    }
    push_more(text, rows.len());
}

/// The files a pull request's brief counts as its blast radius.
fn push_pr_dependents(text: &mut String, result: &Value) {
    let files: Vec<&str> = result
        .get("downstream_dependents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|file| !text.contains(*file))
        .collect();
    if files.is_empty() {
        return;
    }
    text.push_str("\n\n**Downstream dependents:**");
    for file in files.iter().take(NAMED_ROWS) {
        text.push_str(&format!(
            "\n- `{}`",
            crate::domains::display_title::one_line(file)
        ));
    }
    push_more(text, files.len());
}

#[cfg(test)]
#[path = "graph_tests.rs"]
mod tests;

#[cfg(test)]
mod graph_findings_text_tests {
    use super::*;

    #[test]
    fn the_cycles_and_unused_elements_are_named_in_the_text() {
        // #480: "Found 1 circular dependency cycles." named no module.
        let cycles = serde_json::json!({
            "cycles": [{"cycle": ["a.py", "b.py", "a.py"], "cycle_type": "Module", "severity": "Medium"}],
            "total_count": 1,
        });
        assert_eq!(
            listed_findings(&cycles, &["cycles"], 1, None, cycle_line),
            "\n- a.py -> b.py -> a.py (Module, Medium)"
        );
        let unused = serde_json::json!({
            "unused_elements": [
                {"element_type": "Function", "name": "_unused_helper", "file_path": "util.py", "confidence": 0.9},
                {"element_type": "Module", "name": "c.py", "file_path": "c.py", "confidence": 0.7},
            ],
            "total_count": 5,
            "returned_count": 2,
            "truncated": true,
        });
        assert_eq!(
            listed_findings(&unused, &["unused_elements"], 5, Some(2), unused_element_line),
            "\n- Function `_unused_helper` in util.py\n- Module `c.py`\nShowing 3\u{2013}4 of 5. Pass offset=4 for more."
        );
        assert_eq!(
            listed_findings(&serde_json::json!({}), &["cycles"], 3, None, cycle_line),
            ""
        );
    }

    #[test]
    fn the_complex_and_long_functions_are_named() {
        let result = serde_json::json!({
            "summary": {"complex_function_count": 1, "long_function_count": 1},
            "high_complexity_functions": [{"name": "used_c", "file_path": "c.py", "complexity": 12, "line_range": [3, 40]}],
            "long_functions": [{"name": "run", "file_path": "d.py", "line_count": 120, "line_range": [1, 120]}],
        });
        assert_eq!(
            complexity_findings(&result),
            "\nComplex functions:\n- `used_c` in c.py:3, complexity 12\nLong functions:\n- `run` in d.py:1, 120 lines"
        );
        assert_eq!(complexity_findings(&serde_json::json!({"summary": {}})), "");
    }
}

#[cfg(test)]
mod graph_not_built_tests {
    use super::*;

    #[test]
    fn an_empty_analysis_is_recognised_and_a_never_built_graph_is_told_apart() {
        // #370
        for text in [
            "Found 0 dependencies and 0 reverse dependencies for module \"app/service.py\".",
            "Impact analysis for \"x\":\nRisk level: Low\ndirectly affected: 0\naffected modules: 0\n",
            "Found 0 usages of component \"slugify_title\".",
            "No circular dependencies found.",
            "No unused code detected.",
            "Complexity metrics: 0 complex functions, 0 long functions, average complexity 0.00.",
            "Complexity metrics: 0 complex functions and 0 long functions.",
        ] {
            assert!(reports_nothing(&ToolResult::text(text)), "{text}");
        }
        for text in [
            "Found 2 dependencies and 1 reverse dependencies for module \"app/service.py\".",
            "Impact analysis for \"x\":\nRisk level: Low\ndirectly affected: 3\n",
            "Complexity metrics: 0 complex functions, 2 long functions, average complexity 3.10.",
        ] {
            assert!(!reports_nothing(&ToolResult::text(text)), "{text}");
        }
        // The graph status shapes the API answers (QA's retest, 11:53Z).
        assert_eq!(
            graph_not_ready(
                &serde_json::json!({"status": "empty", "node_count": 0, "last_indexed": null})
            )
            .as_deref(),
            Some("status: empty, 0 nodes")
        );
        assert_eq!(
            graph_not_ready(
                &serde_json::json!({"status": "completed", "node_count": 62, "last_indexed": null})
            ),
            None
        );
        assert!(
            graph_not_ready(&serde_json::json!({"status": "completed", "node_count": 0})).is_some()
        );
        assert!(
            graph_not_ready(&serde_json::json!({"status": "processing", "node_count": 10}))
                .is_some()
        );
        let text = graph_not_built_text("status: empty, 0 nodes");
        assert!(
            text.starts_with("[GRAPH NOT BUILT]") && text.contains("graph(action=\"ingest\")"),
            "{text}"
        );
    }

    #[test]
    fn an_analysis_that_says_the_graph_is_not_built_is_believed() {
        // #484: the API answered `graph_built: false`, the graph status asked
        // a moment later already read built, and "No unused code detected"
        // stood for a project of two unused modules.
        let unbuilt = ToolResult::with_structured(
            "No unused code detected.",
            serde_json::json!({"status": "empty", "graph_built": false, "analysis": "unused_code"}),
        );
        assert_eq!(
            reports_graph_not_built(&unbuilt).as_deref(),
            Some("status: empty")
        );
        let text = graph_not_built_text(&reports_graph_not_built(&unbuilt).unwrap());
        assert!(text.starts_with("[GRAPH NOT BUILT]"), "{text}");
        assert!(!text.contains("No unused code detected"), "{text}");
        assert_eq!(
            reports_graph_not_built(&ToolResult::with_structured(
                "No unused code detected.",
                serde_json::json!({"unused_elements": [], "graph_built": true}),
            )),
            None
        );
        assert_eq!(
            reports_graph_not_built(&ToolResult::text("No unused code detected.")),
            None
        );
    }

    #[test]
    fn an_analysis_during_a_build_says_the_graph_is_building() {
        // #467: "No circular dependencies found" for a repo with a cycle,
        // read from a half-written graph.
        let building = ToolResult::with_structured(
            "No circular dependencies found.",
            serde_json::json!({"status": "building", "graph_building": true}),
        );
        assert!(reports_graph_building(&building));
        assert!(!reports_graph_building(&ToolResult::with_structured(
            "No circular dependencies found.",
            serde_json::json!({"cycles": []}),
        )));
        assert!(graph_building_text().starts_with("[GRAPH BUILDING]"));
    }

    #[test]
    fn an_analysis_whose_job_is_running_says_so() {
        // #467: the first call's empty in-progress answer read "No circular
        // dependencies found".
        let running = ToolResult::with_structured(
            "No circular dependencies found.",
            serde_json::json!({"cycles": [], "count": 0,
                               "analysis_status": {"state": "in_progress", "progress_pct": 0}}),
        );
        assert!(reports_analysis_running(&running));
        assert!(reports_nothing(&running));
        let done = ToolResult::with_structured(
            "No circular dependencies found.",
            serde_json::json!({"cycles": [], "analysis_status": {"state": "completed"}}),
        );
        assert!(!reports_analysis_running(&done));
        assert!(analysis_running_text("circular_dependencies").starts_with("[ANALYSIS RUNNING]"));
    }

    #[test]
    fn a_target_the_graph_lacks_is_told_apart_from_an_unbuilt_graph() {
        // #472: before the graph was built every target got "is not in this
        // project's code graph … Check the spelling".
        let http = |status: u16, message: &str| Error::Http {
            status,
            message: message.to_string(),
            code: mcp_types::ErrorCode::UnknownError,
            source: None,
        };
        assert!(error_says_target_not_in_graph(&http(
            404,
            "Not found: \"slugify_title\" is not in this project's code graph: no function, type, module or file has that id, path or name."
        )));
        assert!(!error_says_target_not_in_graph(&http(
            404,
            "Project not found"
        )));
        assert!(!error_says_target_not_in_graph(&http(
            500,
            "\"x\" is not in this project's code graph"
        )));
    }

    #[test]
    fn a_target_type_outside_the_four_is_refused() {
        // #374: "banana" was read as a function.
        for typed in ["module", "Function", "file", "var", " type "] {
            assert!(check_graph_target_type(typed).is_ok(), "{typed}");
        }
        let error = check_graph_target_type("banana").unwrap_err().to_string();
        assert!(
            error.contains(
                "target_type \"banana\" is not one of: module, function, type, variable."
            ),
            "{error}"
        );
    }
}

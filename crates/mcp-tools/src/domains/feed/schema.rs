//! Tool metadata and input schema for the `feed` tool.

use mcp_types::tool::{ToolAnnotations, ToolCategory, ToolMetadata};
use serde_json::Value;

use super::{
    VALID_ACTIONS, VALID_AUDIENCES, VALID_AUTHOR_KINDS, VALID_FEEDBACK_TYPES, VALID_INCLUDES,
    VALID_KINDS, VALID_ORIGINS, VALID_VIEWS,
};
use crate::schema::SchemaBuilder;

pub(super) fn metadata() -> ToolMetadata {
    ToolMetadata {
        name: "feed".to_string(),
        title: "Context Feeds".to_string(),
        description: "Curated activity streams of a workspace, project or topic: what changed and why it matters, with citations. items reads a feed (view=latest|unread|posts|top), ground gives the top items for a task, ensure opens the workspace's or project's feed or creates a topic feed; also post, follow, read, share, feedback, curate, runs, sources. When [FEED] lines appear, open that feed with items before working the same out again. Not durable notes (memory) or live agent messages (coordination). Archive or unshare: `delete`."
            .to_string(),
        category: ToolCategory::Memory,
        annotations: ToolAnnotations::destructive(),
        is_pro: false,
        required_tier: None,
    }
}

pub(super) fn input_schema() -> Value {
    SchemaBuilder::new()
        .description("Read, follow, post to, share, and curate Context Feeds.")
        .string_enum("action", "", VALID_ACTIONS, true)
        .uuid("workspace_id", "UUID", false)
        .uuid("project_id", "UUID", false)
        .uuid(
            "feed_id",
            "UUID, default the active project's or workspace's feed",
            false,
        )
        .string_enum("kind", "For ensure", VALID_KINDS, false)
        .string("name", "ensure kind=topic, update", false)
        .string("description", "ensure kind=topic, update", false)
        .object(
            "topic_spec",
            "ensure kind=topic, update: {keywords, scopes}",
            false,
        )
        .object("curation_settings", "ensure kind=topic, update", false)
        .string_enum("include", "list: default all", VALID_INCLUDES, false)
        .boolean("include_archived", "list", false)
        .string_enum("view", "items: default latest", VALID_VIEWS, false)
        .integer("cursor", "next_cursor of the last page", false)
        .integer("limit", "1-100, default 20 (ground 1-10, default 5)", false)
        .string("since", "items: RFC 3339", false)
        .uuid("item_id", "UUID", false)
        .string("title", "post", false)
        .string("content", "post: markdown", false)
        .array("tags", "post", "string", false)
        .string_enum(
            "author_kind",
            "post: default agent",
            VALID_AUTHOR_KINDS,
            false,
        )
        .string_enum("feedback_type", "", VALID_FEEDBACK_TYPES, false)
        .boolean("pinned_to_sidebar", "follow", false)
        .string("muted_until", "follow: RFC 3339", false)
        .string("digest_frequency", "follow: e.g. realtime or daily", false)
        .integer("last_read_sequence", "read: default the latest", false)
        .uuid("target_workspace_id", "share", false)
        .uuid("target_project_id", "share", false)
        .string_enum("audience", "share: default agents", VALID_AUDIENCES, false)
        .uuid("share_id", "Share grant to revoke (unshare).", false)
        .uuid("source_workspace_id", "sources: one to add", false)
        .uuid("source_project_id", "sources: one to add", false)
        .string_enum("origin", "sources: default explicit", VALID_ORIGINS, false)
        .string(
            "source_key",
            "sources: one to remove, \"<workspace>:<project or ->\"",
            false,
        )
        .string("query", "ground: the task", false)
        .integer(
            "expected_revision",
            "update: the feed's current revision",
            false,
        )
        .string("idempotency_key", "", false)
        .build()
}

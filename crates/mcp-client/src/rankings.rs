//! Rankings: a decision asked in a sentence, and the items it is about in
//! order, each with a reason and the workspace's own records it rests on.
//!
//! The ContextStream API is the one implementation (the Decisions tab shows
//! the same rankings). These calls carry one request each, with the caller's
//! own credential, and every one names the workspace:
//!
//! - `POST /decision-tables/rankings` `{workspace_id, project_id?, question,
//!   from?, rows?, for_all?}` (202) starts one, in the background;
//!   `GET /decision-tables/rankings/:id?workspace_id&after` reads it as it
//!   stands. With `after` (the `updated_at` the caller has) the API holds the
//!   answer until something changes, 8 seconds at most;
//!   `GET /decision-tables/rankings?workspace_id&project_id` lists the recent
//!   ones;
//! - `GET /decision-tables/suggestions?workspace_id&project_id` suggests what
//!   to decide next;
//! - `GET .../rankings/:id/choose?workspace_id&key` drafts the decision that
//!   choosing an item would save, and `POST .../choose` `{workspace_id, key,
//!   title, why, alternatives, team, follow_up?}` saves it;
//! - `POST .../rankings/:id/share` `{workspace_id, shared}` shares a finished
//!   one with its project, or takes that back.
//!
//! A ranking is its maker's until they share it. It is made by the person the
//! credential belongs to, so an agent's ranking is theirs too.

use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use crate::client::{strip_nulls, ContextStreamClient, RequestOptions};
use crate::questions::ListRow;
use mcp_types::Result;

/// Where a ranking's items come from: `kind` of its `from`. `options` are
/// named in the question or beside it; `given` are the rows sent with it.
pub const RANKED_KINDS: &[&str] = &[
    "tickets",
    "issues",
    "decisions",
    "todos",
    "docs",
    "table",
    "options",
    "given",
];

/// The longest question a ranking takes, in characters.
pub const MOST_RANKING_QUESTION_CHARS: usize = 300;

/// How long one held read may take: the API holds it 8 seconds at most.
const HELD_READ: Duration = Duration::from_secs(20);

/// A ranking to start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewRanking {
    pub project_id: Option<Uuid>,
    pub question: String,
    /// Where the items come from; the API reads it from the question without.
    pub from: Option<Value>,
    pub rows: Vec<ListRow>,
    /// Weigh only what everyone who reads the project may read.
    pub for_all: bool,
}

/// The choice of an item, as the person confirmed it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewChoice {
    pub key: String,
    pub title: String,
    pub why: String,
    /// The other options, `{option, rejected_reason}` each.
    pub alternatives: Vec<Value>,
    /// Whether the decision is the team's, or the person's own.
    pub team: bool,
    /// `{review_on?, expected?}`: when to look again, and what is expected.
    pub follow_up: Option<Value>,
}

fn ranking_path(ranking_id: Uuid, rest: &str) -> String {
    format!("/decision-tables/rankings/{ranking_id}{rest}")
}

/// `path` with the workspace, and the project when there is one.
fn scoped(path: &str, workspace_id: Uuid, project_id: Option<Uuid>) -> String {
    match project_id {
        Some(project_id) => format!("{path}?workspace_id={workspace_id}&project_id={project_id}"),
        None => format!("{path}?workspace_id={workspace_id}"),
    }
}

impl ContextStreamClient {
    /// Start ranking what a question asks about, answered `{ranking}` at once
    /// and filled in the background.
    /// Endpoint: `POST /decision-tables/rankings`.
    pub async fn start_ranking(
        &self,
        workspace_id: Option<Uuid>,
        ranking: &NewRanking,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        let mut body = strip_nulls(serde_json::json!({
            "workspace_id": workspace_id,
            "project_id": ranking.project_id,
            "question": ranking.question,
            "from": ranking.from,
        }));
        if !ranking.rows.is_empty() {
            body["rows"] = serde_json::json!(ranking.rows);
        }
        if ranking.for_all {
            body["for_all"] = Value::Bool(true);
        }
        self.post("/decision-tables/rankings", body).await
    }

    /// A ranking the caller made or was shared with, `{ranking}`. With
    /// `after`, as soon as it is no longer as it was then.
    /// Endpoint: `GET /decision-tables/rankings/:id?workspace_id&after`.
    pub async fn get_ranking(
        &self,
        workspace_id: Option<Uuid>,
        ranking_id: Uuid,
        after: Option<&str>,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        let mut path = ranking_path(ranking_id, &format!("?workspace_id={workspace_id}"));
        if let Some(after) = after {
            path.push_str(&format!("&after={}", urlencoding::encode(after)));
        }
        let options = RequestOptions {
            timeout: Some(HELD_READ),
            ..RequestOptions::default()
        };
        self.get_with_options(&path, options).await
    }

    /// The caller's recent rankings and those shared with them, newest first,
    /// `{rankings}`. Endpoint: `GET /decision-tables/rankings`.
    pub async fn list_rankings(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        self.get(&scoped(
            "/decision-tables/rankings",
            workspace_id,
            project_id,
        ))
        .await
    }

    /// What the workspace could decide next, `{suggestions, origin, pending}`.
    /// Endpoint: `GET /decision-tables/suggestions`.
    pub async fn suggest_decisions(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        self.get(&scoped(
            "/decision-tables/suggestions",
            workspace_id,
            project_id,
        ))
        .await
    }

    /// The decision that choosing an item would save, `{draft}`. Nothing is
    /// saved. Endpoint: `GET /decision-tables/rankings/:id/choose`.
    pub async fn draft_ranking_choice(
        &self,
        workspace_id: Option<Uuid>,
        ranking_id: Uuid,
        key: &str,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        self.get(&ranking_path(
            ranking_id,
            &format!(
                "/choose?workspace_id={workspace_id}&key={}",
                urlencoding::encode(key)
            ),
        ))
        .await
    }

    /// Save a chosen item as a decision, `{chosen, already, left_out, ...}`.
    /// The same choice sent again is answered with the decision it became.
    /// Endpoint: `POST /decision-tables/rankings/:id/choose`.
    pub async fn choose_from_ranking(
        &self,
        workspace_id: Option<Uuid>,
        ranking_id: Uuid,
        choice: &NewChoice,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        let body = strip_nulls(serde_json::json!({
            "workspace_id": workspace_id,
            "key": choice.key,
            "title": choice.title,
            "why": choice.why,
            "alternatives": choice.alternatives,
            "team": choice.team,
            "follow_up": choice.follow_up,
        }));
        self.post(&ranking_path(ranking_id, "/choose"), body).await
    }

    /// Share a finished ranking with the readers of its project, or keep it
    /// for its maker again: `{ranking, closed}`, where `closed` says what not
    /// everyone may read, and then nothing was shared.
    /// Endpoint: `POST /decision-tables/rankings/:id/share`.
    pub async fn share_ranking(
        &self,
        workspace_id: Option<Uuid>,
        ranking_id: Uuid,
        shared: bool,
    ) -> Result<Value> {
        let workspace_id = self.question_workspace(workspace_id).await?;
        self.post(
            &ranking_path(ranking_id, "/share"),
            serde_json::json!({ "workspace_id": workspace_id, "shared": shared }),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ranking_is_not_started_twice_by_a_resend_and_a_choice_may_be_sent_again() {
        let id = Uuid::new_v4();
        assert!(crate::client::is_unkeyed_create_request(
            "POST",
            "/api/v1/decision-tables/rankings"
        ));
        for path in ["choose", "share"] {
            assert!(!crate::client::is_unkeyed_create_request(
                "POST",
                &format!("/api/v1/decision-tables/rankings/{id}/{path}")
            ));
        }
    }

    #[test]
    fn a_path_names_the_project_only_when_there_is_one() {
        let (workspace, project) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(
            scoped("/x", workspace, None),
            format!("/x?workspace_id={workspace}")
        );
        assert_eq!(
            scoped("/x", workspace, Some(project)),
            format!("/x?workspace_id={workspace}&project_id={project}")
        );
    }
}

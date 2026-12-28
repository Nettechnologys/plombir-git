//! Reactions to the comments of issues and pull requests (card_17593f7f902c).
//!
//! The two kinds of comment have separate ids and so separate routes, with one
//! implementation behind both, as their attachments do.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rg_db::entities::comment_reaction::Model as Reaction;
use rg_db::ops::comment_kind::CommentKind;
use rg_db::ops::comment_reaction_ops::Summary;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::author_names::AuthorNames;
use crate::api::repo_access::{RepoAuthRead, RepoRead};
use crate::error::AppError;
use crate::pagination::{default_page, default_per_page, PaginationParams};
use crate::AppState;

/// One reaction to a comment.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReactionResponse {
    pub id: i64,
    /// `+1`, `-1`, `laugh`, `hooray`, `confused`, `heart`, `rocket` or `eyes`.
    pub content: String,
    pub author_id: i64,
    pub author: Option<String>,
    /// When the author is a bot, the person it acts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Everybody who gave a comment the same reaction, as the comment carries it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReactionSummary {
    pub content: String,
    pub count: i64,
    /// The usernames of the first ten who gave it.
    pub users: Vec<String>,
    /// The caller's own reaction, to take it back by; `null` when they gave
    /// none, and for a caller who is not signed in.
    pub viewer_reaction_id: Option<i64>,
}

impl From<Summary> for ReactionSummary {
    fn from(summary: Summary) -> Self {
        Self {
            content: summary.content,
            count: summary.count,
            users: summary.users,
            viewer_reaction_id: summary.own_id,
        }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct CreateReactionRequest {
    /// `+1`, `-1`, `laugh`, `hooray`, `confused`, `heart`, `rocket` or `eyes`.
    pub content: String,
}

/// Which reactions of a comment to answer with: a page of them. A page shorter
/// than `per_page` is the last one.
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReactionQuery {
    /// Only the reactions with this content.
    pub content: Option<String>,
    /// Page number, from 1 (the default).
    pub page: Option<u64>,
    /// Reactions per page (1-100, default 20).
    pub per_page: Option<u64>,
}

/// The reactions to the comments `comment_ids`, by comment, for the answers
/// that carry comments.
pub(crate) async fn of_comments(
    db: &rg_db::DatabaseConnection,
    kind: CommentKind,
    comment_ids: &[i64],
    reader: Option<i64>,
) -> Result<std::collections::HashMap<i64, Vec<ReactionSummary>>, AppError> {
    Ok(
        rg_core::reaction::of_comments(db, kind, comment_ids, reader)
            .await
            .map_err(AppError::from)?
            .into_iter()
            .map(|(comment, summaries)| {
                (
                    comment,
                    summaries.into_iter().map(ReactionSummary::from).collect(),
                )
            })
            .collect(),
    )
}

async fn with_authors(
    db: &rg_db::DatabaseConnection,
    reactions: Vec<Reaction>,
) -> Result<Vec<ReactionResponse>, AppError> {
    let mut names = AuthorNames::default();
    names
        .prefetch(db, reactions.iter().map(|reaction| reaction.user_id))
        .await?;
    let mut responses = Vec::with_capacity(reactions.len());
    for reaction in reactions {
        let (author, author_bot_owner) = names.author(db, reaction.user_id).await?;
        responses.push(ReactionResponse {
            id: reaction.id,
            content: reaction.content,
            author_id: reaction.user_id,
            author,
            author_bot_owner,
            created_at: reaction.created_at,
        });
    }
    Ok(responses)
}

async fn list(
    state: &AppState,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
    query: &ReactionQuery,
) -> Result<Response, AppError> {
    let page = PaginationParams::new(
        query.page.unwrap_or_else(default_page),
        query.per_page.unwrap_or_else(default_per_page),
    );
    let reactions = rg_core::reaction::list(
        &state.db,
        repo_id,
        kind,
        comment_id,
        query.content.as_deref(),
        (page.offset(), page.limit()),
    )
    .await
    .map_err(AppError::from)?;
    Ok(Json(with_authors(&state.db, reactions).await?).into_response())
}

/// `201` for a new reaction, `200` for one that was there already.
async fn add(
    state: &AppState,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
    actor_id: i64,
    content: &str,
) -> Result<Response, AppError> {
    let (reaction, new) =
        rg_core::reaction::add(&state.db, repo_id, kind, comment_id, actor_id, content)
            .await
            .map_err(AppError::from)?;
    let status = if new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let response = with_authors(&state.db, vec![reaction])
        .await?
        .pop()
        .ok_or_else(|| AppError::internal("a reaction was lost on the way to its answer"))?;
    Ok((status, Json(response)).into_response())
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}/reactions",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
        ReactionQuery,
    ),
    responses(
        (status = 200, body = Vec<ReactionResponse>),
        (status = 400, body = serde_json::Value),
        (status = 404, body = serde_json::Value),
    ),
)]
pub async fn list_issue_comment_reactions(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    Path((_owner, _name, comment_id)): Path<(String, String, i64)>,
    Query(query): Query<ReactionQuery>,
) -> impl IntoResponse {
    list(&state, repo.id, CommentKind::Issue, comment_id, &query).await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}/reactions",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
    ),
    request_body = CreateReactionRequest,
    responses(
        (status = 200, description = "The caller had reacted so before", body = ReactionResponse),
        (status = 201, body = ReactionResponse),
        (status = 400, body = serde_json::Value),
        (status = 401, body = serde_json::Value),
        (status = 404, body = serde_json::Value),
    ),
)]
pub async fn add_issue_comment_reaction(
    State(state): State<AppState>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Path((_owner, _name, comment_id)): Path<(String, String, i64)>,
    Json(request): Json<CreateReactionRequest>,
) -> impl IntoResponse {
    add(
        &state,
        repo.id,
        CommentKind::Issue,
        comment_id,
        actor_id,
        &request.content,
    )
    .await
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}/reactions/{reaction_id}",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
        ("reaction_id" = i64, Path),
    ),
    responses(
        (status = 204),
        (status = 401, body = serde_json::Value),
        (status = 404, description = "The caller has no such reaction on this comment", body = serde_json::Value),
    ),
)]
pub async fn remove_issue_comment_reaction(
    State(state): State<AppState>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Path((_owner, _name, comment_id, reaction_id)): Path<(String, String, i64, i64)>,
) -> impl IntoResponse {
    let kind = CommentKind::Issue;
    rg_core::reaction::remove(&state.db, repo.id, kind, comment_id, actor_id, reaction_id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(AppError::from)
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
        ReactionQuery,
    ),
    responses(
        (status = 200, body = Vec<ReactionResponse>),
        (status = 400, body = serde_json::Value),
        (status = 404, body = serde_json::Value),
    ),
)]
pub async fn list_review_comment_reactions(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    Path((_owner, _name, comment_id)): Path<(String, String, i64)>,
    Query(query): Query<ReactionQuery>,
) -> impl IntoResponse {
    list(&state, repo.id, CommentKind::Review, comment_id, &query).await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
    ),
    request_body = CreateReactionRequest,
    responses(
        (status = 200, description = "The caller had reacted so before", body = ReactionResponse),
        (status = 201, body = ReactionResponse),
        (status = 400, body = serde_json::Value),
        (status = 401, body = serde_json::Value),
        (status = 404, body = serde_json::Value),
    ),
)]
pub async fn add_review_comment_reaction(
    State(state): State<AppState>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Path((_owner, _name, comment_id)): Path<(String, String, i64)>,
    Json(request): Json<CreateReactionRequest>,
) -> impl IntoResponse {
    add(
        &state,
        repo.id,
        CommentKind::Review,
        comment_id,
        actor_id,
        &request.content,
    )
    .await
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions/{reaction_id}",
    tag = "Reactions",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("comment_id" = i64, Path),
        ("reaction_id" = i64, Path),
    ),
    responses(
        (status = 204),
        (status = 401, body = serde_json::Value),
        (status = 404, description = "The caller has no such reaction on this comment", body = serde_json::Value),
    ),
)]
pub async fn remove_review_comment_reaction(
    State(state): State<AppState>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Path((_owner, _name, comment_id, reaction_id)): Path<(String, String, i64, i64)>,
) -> impl IntoResponse {
    let kind = CommentKind::Review;
    rg_core::reaction::remove(&state.db, repo.id, kind, comment_id, actor_id, reaction_id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(AppError::from)
}

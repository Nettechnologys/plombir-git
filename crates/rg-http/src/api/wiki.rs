//! Wiki REST API endpoints.
//!
//! The wiki of a private repository is as private as its code, and editing one
//! is a write to the repository. Every handler here therefore goes through
//! [`crate::api::repo_access`] — the file used to authenticate the caller on the
//! mutating routes and then never ask whether that caller had anything to do
//! with the repository, which left the whole wiki open to any stranger.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::api::repo_access::{RepoRead, RepoWrite};
use crate::error::AppError;
use crate::AppState;

// ── Request / Response types ──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CreateWikiPageRequest {
    pub title: String,
    pub content: String,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateWikiPageRequest {
    pub content: String,
    pub message: Option<String>,
    /// The `version` of the page the edit was made of. Another one there by now is
    /// a `409`; left out, the page is overwritten whatever it is at.
    pub version: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DeleteWikiPageQuery {
    /// The title of the page to delete, as the list gives it
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct WikiPageResponse {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub message: Option<String>,
    pub author_id: Option<i64>,
    /// Goes up with every edit.
    pub version: i32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct WikiPageSummary {
    pub id: i64,
    pub title: String,
    /// `false` for a title a new page could not have: no address is sure to open the
    /// page, and it is deleted by `DELETE …/wiki?title=`.
    pub addressable: bool,
    pub updated_at: String,
}

fn page_to_response(p: &rg_db::entities::wiki_page::Model) -> WikiPageResponse {
    WikiPageResponse {
        id: p.id,
        title: p.title.clone(),
        content: p.content.clone(),
        message: p.message.clone(),
        author_id: p.author_id,
        version: p.edit_version,
        created_at: p.created_at.to_rfc3339(),
        updated_at: p.updated_at.to_rfc3339(),
    }
}

fn page_to_summary(p: &rg_db::entities::wiki_page::Model) -> WikiPageSummary {
    WikiPageSummary {
        id: p.id,
        title: p.title.clone(),
        addressable: rg_core::wiki::service::check_title(&p.title).is_ok(),
        updated_at: p.updated_at.to_rfc3339(),
    }
}

// ── Handlers ──────────────────────────────────────────────────────────────

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/wiki",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn list_pages(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    match rg_core::wiki::service::list_pages(&state.db, repo.id).await {
        Ok(pages) => {
            let summaries: Vec<WikiPageSummary> = pages.iter().map(page_to_summary).collect();
            (StatusCode::OK, Json(serde_json::json!(summaries))).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/wiki/{title}",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("title" = String, Path, description = "title"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn get_page(
    State(state): State<AppState>,
    Path((_, _, title)): Path<(String, String, String)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    match rg_core::wiki::service::get_page(&state.db, repo.id, &title).await {
        Ok(Some(page)) => (
            StatusCode::OK,
            Json(serde_json::json!(page_to_response(&page))),
        )
            .into_response(),
        Ok(None) => AppError::not_found("page not found").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/wiki",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 409, description = "A page with that title already exists in this repository", body = serde_json::Value),
    ),
)]
pub async fn create_page(
    State(state): State<AppState>,
    RepoWrite {
        repo,
        actor_id: user_id,
    }: RepoWrite,
    Json(body): Json<CreateWikiPageRequest>,
) -> impl IntoResponse {
    match rg_core::wiki::service::create_page(
        &state.db,
        repo.id,
        &body.title,
        &body.content,
        body.message.as_deref(),
        Some(user_id),
    )
    .await
    {
        Ok(page) => {
            let payload = serde_json::json!({ "event": "wiki.created", "page": { "id": page.id, "title": page.title } });
            if let Err(error) = rg_core::webhook::service::trigger_event(
                &state.db_pools(),
                repo.id,
                "wiki.created",
                Some(user_id),
                &payload,
            )
            .await
            {
                tracing::warn!(repo_id = repo.id, error = %format!("{error:#}"), "failed to trigger wiki.created webhook");
            }
            (
                StatusCode::CREATED,
                Json(serde_json::json!(page_to_response(&page))),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/wiki/{title}",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("title" = String, Path, description = "title"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 409, description = "The page is no longer at the `version` the edit was made of", body = serde_json::Value),
    ),
)]
pub async fn update_page(
    State(state): State<AppState>,
    Path((_, _, title)): Path<(String, String, String)>,
    RepoWrite {
        repo,
        actor_id: user_id,
    }: RepoWrite,
    Json(body): Json<UpdateWikiPageRequest>,
) -> impl IntoResponse {
    match rg_core::wiki::service::update_page(
        &state.db,
        repo.id,
        &title,
        &body.content,
        body.message.as_deref(),
        Some(user_id),
        body.version,
    )
    .await
    {
        Ok(page) => {
            let payload = serde_json::json!({ "event": "wiki.updated", "page": { "id": page.id, "title": page.title } });
            if let Err(error) = rg_core::webhook::service::trigger_event(
                &state.db_pools(),
                repo.id,
                "wiki.updated",
                Some(user_id),
                &payload,
            )
            .await
            {
                tracing::warn!(repo_id = repo.id, error = %format!("{error:#}"), "failed to trigger wiki.updated webhook");
            }
            (
                StatusCode::OK,
                Json(serde_json::json!(page_to_response(&page))),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/wiki/{title}",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("title" = String, Path, description = "title"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn delete_page(
    State(state): State<AppState>,
    Path((_, _, title)): Path<(String, String, String)>,
    RepoWrite { repo, actor_id }: RepoWrite,
) -> impl IntoResponse {
    delete_page_titled(&state, &repo, actor_id, &title).await
}

/// `DELETE …/wiki?title=`: a page whose title is no segment of an address.
///
/// Such titles are refused now ([`rg_core::wiki::service::create_page`]), but a page
/// may have one from before: `/wiki/` is the list, and a client resolves `/wiki/..`
/// before it asks.
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/wiki",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        DeleteWikiPageQuery,
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 400, description = "No `title`", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "No page has this title", body = serde_json::Value),
    ),
)]
pub async fn delete_page_by_title(
    State(state): State<AppState>,
    RepoWrite { repo, actor_id }: RepoWrite,
    Query(query): Query<DeleteWikiPageQuery>,
) -> impl IntoResponse {
    delete_page_titled(&state, &repo, actor_id, &query.title).await
}

async fn delete_page_titled(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    actor_id: i64,
    title: &str,
) -> axum::response::Response {
    match rg_core::wiki::service::delete_page(&state.db, repo.id, title).await {
        Ok(()) => {
            let payload =
                serde_json::json!({ "event": "wiki.deleted", "page": { "title": title } });
            if let Err(error) = rg_core::webhook::service::trigger_event(
                &state.db_pools(),
                repo.id,
                "wiki.deleted",
                Some(actor_id),
                &payload,
            )
            .await
            {
                tracing::warn!(repo_id = repo.id, error = %format!("{error:#}"), "failed to trigger wiki.deleted webhook");
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({"message": "page deleted"})),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/{owner}/{name}/wiki/{title}/history
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/wiki/{title}/history",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("title" = String, Path, description = "title"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn list_revisions(
    State(state): State<AppState>,
    Path((_, _, title)): Path<(String, String, String)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    match rg_core::wiki::service::list_revisions(&state.db, repo.id, &title).await {
        Ok(revisions) => (StatusCode::OK, Json(serde_json::json!(revisions))).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/{owner}/{name}/wiki/{title}/revisions/{rev_id}
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/wiki/{title}/revisions/{rev_id}",
    tag = "Wiki",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("title" = String, Path, description = "title"),
        ("rev_id" = i64, Path, description = "revision id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn get_revision(
    State(state): State<AppState>,
    Path((_, _, title, rev_id)): Path<(String, String, String, i64)>,
    // Every part of the route used to be discarded: the revision was fetched by
    // its global id alone, so any revision of any repository could be read
    // through a URL the caller was allowed to open. Owner and name gate the
    // access, and the title scopes which revisions the id may name.
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    match rg_core::wiki::service::get_revision(&state.db, repo.id, &title, rev_id).await {
        Ok(Some(rev)) => (StatusCode::OK, Json(serde_json::json!(rev))).into_response(),
        Ok(None) => AppError::not_found("revision not found").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

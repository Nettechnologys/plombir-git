//! Repository REST API.
//!
//! POST /api/v1/repos              — create repo (auth required)
//! GET  /api/v1/repos/:owner       — list repos by owner (user or org)
//! GET  /api/v1/repos/:owner/:name — get single repo
//!
//! Starring and watching are read-scoped actions, so they go through
//! [`crate::api::repo_access::require_authenticated_read`] rather than merely
//! authenticating the caller. `watch` in particular subscribes the caller to
//! notifications that carry the repository's content (PR titles, branch and
//! milestone names), so an ungated subscribe is a content leak, not just an
//! existence oracle telling `200` from `404 repository not found`.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::api::repo_access::{
    NamespaceAsked, NamespaceCreate, RepoAdmin, RepoAuthRead, RepoOwner, RepoRead, RepoWrite,
    TargetOwner, TargetOwnerOrSelf,
};
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::{
    api::auth::extract_user_id,
    openapi::{
        PaginatedExploreRepoResponse, PaginatedForkResponse, PaginatedRepoResponse,
        PaginatedStargazerResponse,
    },
    AppState,
};
use rg_db::ops::administration_ops::Asker;

/// POST /api/v1/repos
#[derive(Deserialize, ToSchema)]
pub struct CreateRepoRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `private`, the name GitHub and Gitea give this field, is accepted too;
    /// a body that states both is refused.
    #[serde(alias = "private", skip_serializing_if = "Option::is_none")]
    pub is_private: Option<bool>,
    /// Organization name — if provided, create repo under this org
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// Auto-initialize the repo with template files (README, LICENSE, .gitignore)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_init: Option<bool>,
    /// Default branch name (default: "main")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// .gitignore template key (e.g., "go", "rust", "python")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gitignores: Option<String>,
    /// LICENSE template key (e.g., "mit", "apache-2.0", "gpl-3.0")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// README template key (e.g., "default")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readme: Option<String>,
    /// Default issue label set ("none", "default", "scrum")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_labels: Option<String>,
}

/// The namespace is the optional `org` field, and its absence means "under my
/// own account" — the half-open shape [`TargetOwnerOrSelf`] exists for. Whether
/// the caller may create there is [`NamespaceCreate`]'s answer, not this
/// handler's.
impl TargetOwnerOrSelf for CreateRepoRequest {
    fn target_owner_or_self(&self) -> Option<&str> {
        self.org.as_deref()
    }

    fn new_repo_name(&self) -> Option<&str> {
        Some(&self.name)
    }
}

/// Repository response (matches DB model fields exposed to API).
#[derive(serde::Serialize, ToSchema)]
pub struct RepoResponse {
    pub id: i64,
    pub owner_id: i64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub is_private: bool,
    pub default_branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_id: Option<i64>,
    pub stars_count: i64,
    pub forks_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_repo_id: Option<i64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
    /// What the signed-in caller may do here — `admin`, `write` or `read`;
    /// absent for an anonymous reader. Only `GET /repos/{owner}/{name}`
    /// carries it. It tells a client which actions to offer; every write is
    /// still decided by its own route, and a scoped token may be refused what
    /// its owner's level here allows.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub viewer_permission: Option<&'static str>,
    /// The namespace the repository lives in now — only on `GET`. A request
    /// for an address a rename or a transfer left is redirected here, and this
    /// is how the web app learns the address to show (card_e83bf21a5e5b).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// The repository's page in the web app — absent when the instance has no
    /// `external_url` to build it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
}

/// Public repository row as it appears in the explore listing.
///
/// This is intentionally not [`RepoResponse`]: explore exposes an owner's
/// display name so clients can build the repository URL, while withholding
/// fields that are irrelevant to the public catalogue.
#[derive(serde::Serialize, ToSchema)]
pub struct ExploreRepoResponse {
    pub id: i64,
    pub owner_id: i64,
    pub owner_name: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub stars_count: i64,
    pub forks_count: i64,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// The repository's page in the web app, when `external_url` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
}

/// Public account identity rendered in a repository's stargazer list.
#[derive(serde::Serialize, ToSchema)]
pub struct StargazerResponse {
    pub user_id: i64,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub starred_at: chrono::DateTime<chrono::Utc>,
}

impl From<rg_db::ops::repo_star_ops::Stargazer> for StargazerResponse {
    fn from(stargazer: rg_db::ops::repo_star_ops::Stargazer) -> Self {
        Self {
            user_id: stargazer.user_id,
            username: stargazer.username,
            display_name: stargazer.display_name,
            avatar_url: stargazer.avatar_url,
            starred_at: stargazer.starred_at,
        }
    }
}

/// Repository fork together with the namespace used to address it.
#[derive(serde::Serialize, ToSchema)]
pub struct ForkResponse {
    pub id: i64,
    pub owner_id: i64,
    pub owner_name: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub is_private: bool,
    pub default_branch: String,
    pub fork_id: Option<i64>,
    pub stars_count: i64,
    pub forks_count: i64,
    pub org_id: Option<i64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
    pub origin_repo_id: Option<i64>,
}

impl From<rg_core::repo::service::ForkSummary> for ForkResponse {
    fn from(fork: rg_core::repo::service::ForkSummary) -> Self {
        Self {
            id: fork.repo.id,
            owner_id: fork.repo.owner_id,
            owner_name: fork.owner_name,
            name: fork.repo.name,
            description: fork.repo.description,
            is_private: fork.repo.is_private,
            default_branch: fork.repo.default_branch,
            fork_id: fork.repo.fork_id,
            stars_count: fork.repo.stars_count,
            forks_count: fork.repo.forks_count,
            org_id: fork.repo.org_id,
            created_at: fork.repo.created_at,
            updated_at: fork.repo.updated_at,
            deleted_at: fork.repo.deleted_at,
            origin_repo_id: fork.repo.origin_repo_id,
        }
    }
}

/// A default branch is a ref every push to it builds, so its full name has to
/// fit where a pipeline records it.
fn check_default_branch_length(branch: Option<&str>) -> Result<(), AppError> {
    branch.map_or(Ok(()), |branch| {
        rg_git::refname::check_new_refname_length(&format!("refs/heads/{branch}"))
            .map_err(AppError::bad_request)
    })
}

#[utoipa::path(
    post,
    path = "/repos",
    tag = "Repositories",
    request_body = CreateRepoRequest,
    responses(
        (status = 201, description = "Repository created", body = RepoResponse),
        (status = 400, description = "Invalid input", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden (org membership required)", body = serde_json::Value),
        (status = 409, description = "A repository of that name already exists in the namespace", body = serde_json::Value),
    )
)]
pub async fn create_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    // The namespace this repository lands in is named by the *body* — the
    // optional `org` field — so the gate over it is the body extractor, and the
    // organization id it resolved comes back with it. The handler used to ask
    // the question itself, with a copy of the membership rule that had drifted
    // twice over: its `_` arm answered `403 you are not a member of this
    // organization` to a failed *lookup*, and an unknown organization got a
    // `404` that told an outsider the account exists (card_1e1ed1ee06f1).
    //
    // Being a body extractor it has to come last.
    NamespaceCreate {
        actor_id: owner_id,
        org_id,
        body,
        ..
    }: NamespaceCreate<CreateRepoRequest>,
) -> impl IntoResponse {
    if let Err(error) = check_default_branch_length(body.default_branch.as_deref()) {
        return error.into_response();
    }
    // Get owner identity for template substitution and initial commit author.
    let owner_user = match rg_db::ops::user_ops::find_by_id(&state.db, owner_id).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            return AppError::unauthorized("invalid token subject".to_string()).into_response()
        }
        Err(e) => return AppError::from(e).into_response(),
    };
    // The name comes from the account row rather than from the token's
    // `username` claim: a session minted before a rename still carries the old
    // spelling, and this name ends up in the commit author and the audit entry.
    let username = owner_user.username.clone();
    // The actor is resolved through the one type that may fill the actor column;
    // `username` below is the *namespace* the repository lands in, which is a
    // different thing that merely happens to match for a personal repository.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, owner_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let owner_display = owner_user
        .display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| username.clone());

    let opts = rg_core::repo::service::CreateRepoOptions {
        by: Some(owner_id),
        owner_id,
        name: body.name.clone(),
        description: body.description.clone(),
        is_private: body.is_private.unwrap_or(false),
        org_id,
        default_branch: body.default_branch.clone(),
        auto_init: body.auto_init.unwrap_or(false),
        gitignores: body.gitignores.clone(),
        license: body.license.clone(),
        readme: body.readme.clone(),
        issue_labels: body.issue_labels.clone(),
        owner_display_name: owner_display,
        git_author_name: Some(username.clone()),
        git_author_email: Some(owner_user.email.clone()),
    };

    match rg_core::repo::service::create_repo_with_opts(&state.db, opts, state.repo_root.as_path())
        .await
    {
        Ok(repo) => {
            // Record audit log
            let details = serde_json::json!({
                "name": body.name,
                "is_private": body.is_private.unwrap_or(false),
                "org": body.org.as_deref(),
                "auto_init": body.auto_init.unwrap_or(false),
                "default_branch": body.default_branch.as_deref(),
                "gitignores": body.gitignores.as_deref(),
                "license": body.license.as_deref(),
                "readme": body.readme.as_deref(),
                "issue_labels": body.issue_labels.as_deref(),
            });
            let resource_name =
                format!("{}/{}", body.org.as_deref().unwrap_or(&username), body.name);
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "repo.create",
                Some("repo"),
                Some(repo.id),
                Some(&resource_name),
                Some(&headers),
                Some(details),
            )
            .await;

            // `repo_created` is recorded inside
            // `rg_core::repo::service::create_repo_with_opts` so the REST path
            // and the import subsystem both count through one site.
            let namespace = body.org.as_deref().unwrap_or(&username);
            let html_url = crate::html_url::Links::new(&state, namespace, &repo.name).repo();
            (
                StatusCode::CREATED,
                Json(crate::html_url::with_html_url(&repo, html_url)),
            )
                .into_response()
        }
        // A rejected name and a name already in use are typed `InvalidRequest`
        // and stay 400. The `gix init`, the `create_dir_all` under `repo_root`
        // and the insert are ours: a bind-mounted repo root the process cannot
        // write used to be reported as the caller's malformed request, with the
        // errno and the server-side path in the body (H-05).
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner
/// Lists repos for either a user or an organization.
#[derive(Deserialize)]
pub struct ListReposQuery {
    #[serde(flatten)]
    pub pagination: PaginationParams,
}

#[utoipa::path(
    get,
    path = "/repos/{owner}",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "Username or organization name"),
        ("page" = Option<u64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<u64>, Query, description = "Items per page (1-100)"),
    ),
    responses(
        (status = 200, description = "List of repositories", body = PaginatedRepoResponse),
        (status = 404, description = "Owner not found", body = serde_json::Value),
        (status = 500, description = "Internal server error", body = serde_json::Value),
    )
)]
pub async fn list_repos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(owner): Path<String>,
    Query(params): Query<ListReposQuery>,
) -> impl IntoResponse {
    let pagination = params.pagination.clamp();
    let offset = pagination.offset();
    let limit = pagination.limit();
    // An owner's shop window is not the same page for everyone: the listing has
    // to be filtered to what the caller may read, and in SQL, so that page size
    // and `total` stay honest. `explore` next door already did this by only ever
    // querying public repos.
    let viewer_id = extract_user_id(&headers, &state.jwt_secret);

    // Try user first. A failed lookup is not evidence that the owner is absent:
    // preserve the DB error so connection outages stay retryable server errors.
    let user = match rg_db::ops::user_ops::find_by_username(&state.db, &owner).await {
        Ok(user) => user,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Some(user) = user {
        match rg_db::ops::repo_ops::list_personal_by_owner_visible_to(
            &state.db, user.id, viewer_id, offset, limit,
        )
        .await
        {
            Ok((data, total)) => {
                let data = repos_with_html_urls(&state, &owner, data);
                return (
                    StatusCode::OK,
                    Json(PaginatedResponse::new(data, &pagination, total as u64)),
                )
                    .into_response();
            }
            Err(e) => return AppError::from(e).into_response(),
        }
    }

    // Try organization only after a successful user lookup that found no row.
    let org = match rg_db::ops::org_ops::get_org_by_name(&state.db, &owner).await {
        Ok(org) => org,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Some(org) = org {
        let seen = match super::orgs::may_see_org(&state.db, &org, viewer_id).await {
            Ok(seen) => seen,
            Err(error) => return error.into_response(),
        };
        match rg_db::ops::repo_ops::list_by_org_visible_to(
            &state.db, org.id, viewer_id, offset, limit,
        )
        .await
        {
            // A private organization is not there for an outsider, and an
            // empty page would say it is (audit finding F9). One who was let
            // into a repository of it, or a public repository in it, already
            // says so.
            Ok((_, 0)) if !seen => {}
            Ok((data, total)) => {
                let data = repos_with_html_urls(&state, &owner, data);
                return (
                    StatusCode::OK,
                    Json(PaginatedResponse::new(data, &pagination, total as u64)),
                )
                    .into_response();
            }
            Err(e) => return AppError::from(e).into_response(),
        }
    }

    AppError::not_found("owner not found (neither user nor organization)".to_string())
        .into_response()
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "Username or organization name"),
        ("name" = String, Path, description = "Repository name"),
    ),
    responses(
        (status = 200, description = "Repository details", body = RepoResponse),
        (status = 401, description = "Authentication required", body = serde_json::Value),
        (status = 403, description = "Access denied", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
        (status = 500, description = "Internal server error", body = serde_json::Value),
    )
)]
/// GET /api/v1/repos/:owner/:name
/// Gets a single repo, supporting both user and org owners.
pub async fn get_repo(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((owner, _name)): Path<(String, String)>,
    RepoRead { repo }: RepoRead,
) -> impl IntoResponse {
    let viewer_permission = match viewer_permission(&state, &headers, &repo).await {
        Ok(permission) => permission,
        Err(e) => return e.into_response(),
    };
    let mut body = serde_json::json!(repo);
    if let Some(fields) = body.as_object_mut() {
        if let Some(permission) = viewer_permission {
            fields.insert("viewer_permission".into(), permission.into());
        }
        if let Some(url) = crate::html_url::Links::new(&state, &owner, &repo.name).repo() {
            fields.insert("html_url".into(), url.into());
        }
        // The path resolved to this repository, so its owner segment is the
        // namespace's current name.
        fields.insert("owner_name".into(), owner.into());
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// An owner's repository rows, each with the page it lives on.
fn repos_with_html_urls(
    state: &AppState,
    owner: &str,
    repos: Vec<rg_db::entities::repository::Model>,
) -> Vec<serde_json::Value> {
    repos
        .into_iter()
        .map(|repo| {
            let html_url = crate::html_url::Links::new(state, owner, &repo.name).repo();
            crate::html_url::with_html_url(repo, html_url)
        })
        .collect()
}

/// The caller's level on `repo`, for [`RepoResponse::viewer_permission`]:
/// the gate module's own questions, asked once each.
async fn viewer_permission(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    repo: &rg_db::entities::repository::Model,
) -> Result<Option<&'static str>, AppError> {
    let Some(actor_id) = super::auth::extract_user_id(headers, &state.jwt_secret) else {
        return Ok(None);
    };
    if crate::api::repo_access::may_admin(state, repo, Some(actor_id)).await? {
        return Ok(Some("admin"));
    }
    if crate::api::repo_access::may_write(state, repo, Some(actor_id)).await? {
        return Ok(Some("write"));
    }
    Ok(Some("read"))
}

// ── Star/Watch/Delete handlers ───────────────────────────────────────────────

/// Request body for watch state.
#[derive(serde::Deserialize, ToSchema)]
pub struct WatchRequest {
    pub state: String,
}

/// PUT /api/v1/repos/:owner/:name/star
#[utoipa::path(
    put,
    path = "/repos/{owner}/{name}/star",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn star_repo(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAuthRead {
        repo,
        actor_id: user_id,
    }: RepoAuthRead,
) -> impl IntoResponse {
    // Read-scoped: see the module note on starring/watching a private repo.

    match rg_core::repo::service::toggle_star(&state.db, user_id, repo.id).await {
        Ok(starred) => {
            if starred {
                crate::metrics::recorder::star_given();
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({ "starred": starred })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/starred
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/starred",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_starred_status(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAuthRead {
        repo,
        actor_id: user_id,
    }: RepoAuthRead,
) -> impl IntoResponse {
    // Read-scoped: see the module note on starring/watching a private repo.

    match rg_core::repo::service::is_starred(&state.db, user_id, repo.id).await {
        Ok(starred) => (
            StatusCode::OK,
            Json(serde_json::json!({ "starred": starred })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/stargazers
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/stargazers",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = PaginatedStargazerResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_stargazers(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    Path((_, _)): Path<(String, String)>,
    Query(params): Query<PaginationParams>,
) -> impl IntoResponse {
    let pagination = params.clamp();
    let offset = pagination.offset();
    let limit = pagination.limit();

    match rg_core::repo::service::list_stargazers(&state.db, repo.id, offset, limit).await {
        Ok((stargazers, total)) => {
            let stargazers = stargazers
                .into_iter()
                .map(StargazerResponse::from)
                .collect();
            (
                StatusCode::OK,
                Json(PaginatedResponse::new(
                    stargazers,
                    &pagination,
                    total as u64,
                )),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/watch
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/watch",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_watch_status(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAuthRead {
        repo,
        actor_id: user_id,
    }: RepoAuthRead,
) -> impl IntoResponse {
    // Read-scoped: see the module note on starring/watching a private repo.

    match rg_core::repo::service::get_watch(&state.db, user_id, repo.id).await {
        Ok(watch_state) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "watch_state": watch_state.unwrap_or_else(|| "not_watching".to_string())
            })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// PUT /api/v1/repos/:owner/:name/watch
#[utoipa::path(
    put,
    path = "/repos/{owner}/{name}/watch",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 400, description = "Unknown watch state", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "Repository or account disappeared while saving the watch state", body = serde_json::Value),
    ),
)]
pub async fn watch_repo(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAuthRead {
        repo,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(body): Json<WatchRequest>,
) -> impl IntoResponse {
    // Read-scoped: see the module note on starring/watching a private repo.

    match rg_core::repo::service::set_watch(&state.db, user_id, repo.id, &body.state).await {
        Ok(watch_state) => (
            StatusCode::OK,
            Json(serde_json::json!({ "watch_state": watch_state })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/repos/:owner/:name/watch
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/watch",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "Repository or account disappeared while saving the watch state", body = serde_json::Value),
    ),
)]
pub async fn unwatch_repo(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAuthRead {
        repo,
        actor_id: user_id,
    }: RepoAuthRead,
) -> impl IntoResponse {
    // Read-scoped: see the module note on starring/watching a private repo.

    let unwatched = rg_core::repo::service::WatchState::NotWatching;
    match rg_core::repo::service::set_watch(&state.db, user_id, repo.id, unwatched.as_str()).await {
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({ "watch_state": unwatched.as_str() })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/repos/:owner/:name
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "Repository still has active CI pipelines, or is being moved, deleted or imported into right now", body = serde_json::Value),
    ),
)]
pub async fn delete_repo_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    RepoOwner {
        repo,
        actor_id: user_id,
    }: RepoOwner,
    super::auth::SudoUser(_): super::auth::SudoUser,
) -> impl IntoResponse {
    // Only the audit trail's actor name; the ownership decision above it is the
    // extractor's and is not re-litigated here. A missing row is the server's
    // inconsistency, not the caller's fault — the id came from a gate that
    // resolved it against a repository this account owns — so it is a `500`.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, user_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    let audit = rg_core::audit::AuditEvent::new(
        &audit_actor,
        "repo.delete",
        Some("repo"),
        Some(repo.id),
        Some(&format!("{owner}/{name}")),
        Some(&headers),
        Some(serde_json::json!({ "owner": owner, "name": name })),
    );

    // From the first rename to the last cleanup this is one operation, and a
    // client that hangs up in between must not leave the row and the bytes
    // telling two stories (F49).
    let operation = state.clone();
    let deleted = state
        .tracked_ref_operation(async move {
            let done = rg_core::repo::service::delete_repo_with_audit(
                &operation.db,
                &operation.repo_root,
                operation.blob_storage.as_ref(),
                operation.oci_storage.as_ref(),
                &repo,
                &audit,
                Some(Asker::Owner(user_id)),
            )
            .await;
            operation.notification_hub.access_changed();
            done
        })
        .await;

    match deleted {
        // The deletion is counted by `rg_core::repo::service`
        // itself — organization and account retirement reach it without a
        // handler — so recording it again here would double-count this path.
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "deleted": true }))).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Fork handlers ──────────────────────────────────────────────────────

/// Optional destination for a fork. An absent `org` — including the historical
/// request with no body at all — means the caller's personal namespace.
#[derive(Default, Deserialize, ToSchema)]
pub struct ForkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
}

impl TargetOwnerOrSelf for ForkRequest {
    fn target_owner_or_self(&self) -> Option<&str> {
        self.org.as_deref()
    }

    /// A fork keeps the name of its source.
    fn new_repo_name(&self) -> Option<&str> {
        None
    }

    fn from_empty_body() -> Option<Self> {
        Some(Self::default())
    }
}

/// POST /api/v1/repos/:owner/:name/fork
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/fork",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body = Option<ForkRequest>,
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Source repository not readable, or destination namespace not writable by this caller", body = serde_json::Value),
        (status = 404, description = "No such source repository", body = serde_json::Value),
        (status = 409, description = "The destination namespace already holds a repository of that name, or an LFS object the fork needs is gone from the source", body = serde_json::Value),
        (status = 413, description = "The source's LFS objects, which the fork copies, do not fit one repository's `[limits].repo_quota_mb` budget", body = serde_json::Value),
    ),
)]
pub async fn fork_repo_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    // Forking reads the source, so the level the route table declares is the
    // level the signature takes. The handler used to take no repository gate at
    // all and let `rg_core::repo::service::fork_repo` decide, off its own
    // `can_read_repo` — a copy of the rule one crate away from
    // `api::repo_access`, where no guard in this crate could see it
    // (card_b38bfb0f2b40). The extractor also widens what counts as a session:
    // the old in-body `extract_bearer_claims` accepted only
    // `Authorization: Bearer`, so the browser — which holds the HttpOnly
    // `plombir_git_token` cookie and no header — got a `401` from the fork button.
    RepoAuthRead { repo: source, .. }: RepoAuthRead,
    Path((owner, name)): Path<(String, String)>,
    // The source and destination are independent gates. `RepoAuthRead` above
    // proves the caller may clone the source; this body extractor resolves and
    // authorizes the namespace the new row and bare repository will occupy.
    // It has to be last because it consumes the request body.
    NamespaceCreate {
        actor_id: user_id,
        org_id,
        namespace_name,
        body: _,
    }: NamespaceCreate<ForkRequest>,
) -> impl IntoResponse {
    // Tracked: the clone and the LFS objects are in place before there is a row
    // that names them, and a client that hangs up must not leave them behind.
    let (owned_state, source_owner) = (state.clone(), owner.clone());
    let forked = state
        .tracked_ref_operation(async move {
            rg_core::repo::service::fork_repo(
                &owned_state.db,
                user_id,
                org_id,
                namespace_name.as_deref(),
                &source_owner,
                &source,
                owned_state.blob_storage.as_ref(),
                &owned_state.repo_root,
                &owned_state.storage_limits,
            )
            .await
        })
        .await;
    match forked {
        Ok(rg_core::repo::service::ForkedRepo { repo, owner_name }) => {
            // Record audit log. The fork is named the way every other record in
            // this module names a repository — `owner/name` — not `<user id>/name`:
            // an audit row is read by a human looking for a path that exists.
            // The name is the one the fork actually landed under, taken from the
            // account row rather than from the session's `username` claim: a
            // session minted before a rename still carries the old spelling.
            let details = serde_json::json!({
                "source_owner": owner,
                "source_name": name,
                "fork_owner": owner_name
            });
            let resource_name = format!("{owner_name}/{}", repo.name);
            let audit_actor =
                rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, user_id).await;
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "repo.fork",
                Some("repo"),
                Some(repo.id),
                Some(&resource_name),
                Some(&headers),
                Some(details),
            )
            .await;

            crate::metrics::recorder::repo_forked();
            // `201`, not `202`: the clone and the row are both done by the time
            // this returns, and the body is the created repository. The route
            // has always *declared* `201` above — nothing could notice the
            // disagreement while every fork was a 500.
            let html_url = crate::html_url::Links::new(&state, &owner_name, &repo.name).repo();
            (
                StatusCode::CREATED,
                Json(crate::html_url::with_html_url(&repo, html_url)),
            )
                .into_response()
        }
        // Absent source → 404 and a private source the caller may not read →
        // 403, both from the extractor above; a name already taken in their
        // account → 400 from here. The `git clone --bare` behind them is ours
        // and reports as a 5xx instead of handing the client the git command
        // line in a 400 body.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/forks
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/forks",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = PaginatedForkResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_forks_handler(
    State(state): State<AppState>,
    RepoRead { repo, .. }: RepoRead,
    headers: HeaderMap,
    Query(params): Query<PaginationParams>,
) -> impl IntoResponse {
    let pagination = params.clamp();
    let offset = pagination.offset();
    let limit = pagination.limit();
    // A fork is a repository of its own: reading the parent is no licence to
    // see a private fork of it (card_bb2ef2307588).
    let viewer_id = extract_user_id(&headers, &state.jwt_secret);

    match rg_core::repo::service::list_forks(&state.db, repo.id, viewer_id, offset, limit).await {
        Ok((forks, total)) => {
            let forks = forks.into_iter().map(ForkResponse::from).collect();
            (
                StatusCode::OK,
                Json(PaginatedResponse::new(forks, &pagination, total as u64)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Transfer handler ──────────────────────────────────────────────────

#[derive(serde::Deserialize, ToSchema)]
pub struct TransferRequest {
    pub new_owner: String,
}

/// The destination namespace is named by the body, so the gate over it is a
/// body extractor — see [`NamespaceCreate`]. The repository's *name* is not in
/// the payload: a transfer keeps it and takes it from the route.
impl TargetOwner for TransferRequest {
    fn target_owner(&self) -> &str {
        &self.new_owner
    }
}

/// What goes on working in the repository for those who lose their access to it when it
/// goes to another namespace: keys, webhooks and mirrors they set up, and bots of theirs.
/// GET /api/v1/repos/:owner/:name/transfer/left-access
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/transfer/left-access",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("new_owner" = String, Query, description = "The namespace the repository would go to"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working, each with the `left_by` who \
          set it up; the transfer takes it along with `revoke_left_access`. `unattributed`: what \
          is there without anybody's name on it, which it does not", body = serde_json::Value),
        (status = 400, description = "No new owner named", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Not the owner of the repository, or no right to add one to that namespace", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
    ),
)]
pub async fn transfer_leftovers(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoOwner { repo, .. }: RepoOwner,
    NamespaceAsked {
        actor_id, org_id, ..
    }: NamespaceAsked<TransferRequest>,
) -> impl IntoResponse {
    // A personal namespace somebody may add to is their own.
    let moved = rg_db::entities::repository::Model {
        owner_id: actor_id,
        org_id,
        ..repo.clone()
    };
    match rg_core::left_access::by_transfer(&state.db, &owner, &repo, &moved).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// POST /api/v1/repos/:owner/:name/transfer
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/transfer",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what goes on \
          working for those who lose their access with the transfer (see …/transfer/left-access). \
          Default: false"),
    ),
    request_body = TransferRequest,
    responses(
        (status = 200, description = "The repository at its new address; with `revoke_left_access`, \
          `revoked` lists what was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run of somebody who has no \
          access any more is still going: `agent_runs_stopping` is true, and the run ends within a \
          minute", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden (source not owned, or destination namespace is someone else's)", body = serde_json::Value),
        (status = 409, description = "The destination namespace already holds a repository of that name, or the repository is being moved, deleted or imported into right now", body = serde_json::Value),
    ),
)]
pub async fn transfer_repo_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    // Two namespaces, two gates. `RepoOwner` gates the *source*: `transfer_repo`
    // checks ownership too, and keeps doing so — the service is reachable from
    // elsewhere — but the extractor makes the route state the level it needs
    // instead of the route table asserting `RepoOwner` while the only
    // enforcement lives three calls down.
    RepoOwner { repo, .. }: RepoOwner,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<super::collaborators::RemovalQuery>,
    // `NamespaceCreate` gates the *destination*, which is the half nobody was
    // asking about: `new_owner` arrives in the payload, so no path extractor
    // reaches it, and a transfer into a stranger's account went through with a
    // `200`. Being a body extractor it has to come last.
    NamespaceCreate {
        actor_id: user_id,
        body,
        // The resolved destination organization id is not needed here: the
        // service resolves the destination itself when it rewrites the row.
        ..
    }: NamespaceCreate<TransferRequest>,
) -> impl IntoResponse {
    // Only the audit trail's actor name; both access decisions above it are the
    // extractors' and are not re-litigated here, for the reason spelled out on
    // `delete_repo` above.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, user_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    let audit = rg_core::audit::AuditEvent::new(
        &audit_actor,
        "repo.transfer",
        Some("repo"),
        Some(repo.id),
        Some(&format!("{}/{name}", body.new_owner)),
        Some(&headers),
        Some(serde_json::json!({
            "old_owner": owner,
            "new_owner": body.new_owner,
            "name": name
        })),
    );

    // The bytes move before the row does, and until both have the repository
    // answers `500` at either address: one operation, whoever is still waiting
    // for the answer (F72).
    let operation = state.clone();
    let transferred = state
        .tracked_ref_operation(async move {
            let (db, repo_root) = (&operation.db, &operation.repo_root);
            let (blobs, images) = (
                operation.blob_storage.as_ref(),
                operation.oci_storage.as_ref(),
            );
            let to = &body.new_owner;
            let done = if query.revoke_left_access {
                rg_core::repo::service::transfer_repo_with_left_access(
                    db, repo.id, user_id, &owner, &name, to, repo_root, blobs, images, &audit,
                )
                .await
                .map(|(repo, revoked)| (repo, Some(revoked)))
            } else {
                rg_core::repo::service::transfer_repo(
                    db, repo.id, user_id, &owner, &name, to, repo_root, blobs, images, &audit,
                )
                .await
                .map(|repo| (repo, None))
            };
            operation.notification_hub.access_changed();
            // Also if it stays where it was: a queue may have met it on the way.
            operation.wake_merge_queues_waiting_for(repo.id).await;
            let (repo, revoked) = done?;
            let pools = operation.db_pools();
            let runs = rg_core::left_access::end_runs_left_behind(&pools, repo.id, user_id).await;
            Ok::<_, anyhow::Error>((repo, revoked, runs))
        })
        .await;

    match transferred {
        Ok((repo, revoked, runs)) => super::agent_runs::withdrawn_answer(
            runs,
            super::collaborators::with_revoked(serde_json::json!(repo), revoked),
        ),
        // Unknown repository → 404, non-owner → 403, unknown destination owner or
        // a name already taken there → 400. The directory rename that moves the
        // repository on disk is ours and no longer masquerades as a bad request.
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Repository settings ───────────────────────────────────────────────

/// The settings `PATCH /repos/{owner}/{name}` edits. An absent key leaves its
/// setting alone.
#[derive(serde::Deserialize, ToSchema)]
pub struct UpdateRepoRequest {
    /// `null` or `""` clears it.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    #[schema(value_type = Option<String>)]
    pub description: Option<Option<String>>,
    /// `private` is accepted too; a body that states both is refused.
    #[serde(default, alias = "private")]
    pub is_private: Option<bool>,
    /// An existing branch; `HEAD` of the repository moves to it.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// A new name in the same namespace. Every storage keyed by
    /// `<owner>/<name>` moves with it; the repository keeps its id.
    #[serde(default)]
    pub name: Option<String>,
}

/// PATCH /api/v1/repos/:owner/:name
///
/// The repository's description, visibility, default branch and name
/// (card_3625a7b89abb). Repository administrators only. What one request asks
/// for is changed together or not at all. A visibility change and a rename are
/// written to the audit log with it.
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body = UpdateRepoRequest,
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 400, description = "Unknown branch, invalid name or description", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
        (status = 409, description = "The namespace already holds a repository of that name, or the repository is being moved, deleted or imported into right now", body = serde_json::Value),
    ),
)]
pub async fn update_repo_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    fresh_proof: Result<super::auth::SudoUser, AppError>,
    Json(body): Json<UpdateRepoRequest>,
) -> impl IntoResponse {
    if let Err(error) = check_default_branch_length(body.default_branch.as_deref()) {
        return error.into_response();
    }
    // A supplied visibility field can change access, including in a racing write.
    // Preserve ordinary metadata edits while requiring proof for every such patch.
    if body.is_private.is_some() {
        if let Err(refusal) = fresh_proof {
            return refusal.into_response();
        }
    }

    for segment in [&owner, &name] {
        if let Err(e) = rg_core::platform::validate_repo_path(segment) {
            return AppError::bad_request(e.to_string()).into_response();
        }
    }
    // Before anything is written, so a refused rename leaves the other fields of
    // the same patch alone too.
    if let Some(new_name) = body.name.as_deref().filter(|new_name| *new_name != name) {
        if let Err(refusal) =
            super::repo_access::require_rename_to(&state, &repo, actor_id, new_name).await
        {
            return refusal.into_response();
        }
    }
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let was_private = repo.is_private;
    let settings = rg_core::repo::service::RepoSettingsChange {
        by: Some(Asker::Administrator(actor_id)),
        description: body.description,
        is_private: body.is_private,
        default_branch: body.default_branch,
        visibility_audit: body.is_private.map(|is_private| {
            rg_core::audit::AuditEvent::new(
                &audit_actor,
                "repo.visibility_change",
                Some("repo"),
                Some(repo.id),
                Some(&format!("{owner}/{name}")),
                Some(&headers),
                Some(serde_json::json!({ "is_private": is_private })),
            )
        }),
    };
    let answer = |updated: anyhow::Result<rg_db::entities::repository::Model>| match updated {
        Ok(updated) => {
            if updated.is_private != was_private {
                state.notification_hub.access_changed();
            }
            (StatusCode::OK, Json(serde_json::json!(updated))).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    };

    let Some(new_name) = body.name.filter(|new_name| *new_name != name) else {
        return answer(
            rg_core::repo::service::update_repo_settings(
                &state.db,
                &state.repo_root,
                &repo,
                settings,
            )
            .await,
        );
    };
    let audit = rg_core::audit::AuditEvent::new(
        &audit_actor,
        "repo.rename",
        Some("repo"),
        Some(repo.id),
        Some(&format!("{owner}/{new_name}")),
        Some(&headers),
        Some(serde_json::json!({ "old_name": name, "new_name": new_name })),
    );
    // A rename is a transfer that stays in its namespace, and is cut the same
    // way when its client leaves.
    let operation = state.clone();
    let renamed = state
        .tracked_ref_operation(async move {
            let renamed = rg_core::repo::service::rename_repo(
                &operation.db,
                repo.id,
                &owner,
                &name,
                &new_name,
                settings,
                &operation.repo_root,
                operation.blob_storage.as_ref(),
                operation.oci_storage.as_ref(),
                &audit,
            )
            .await;
            // Also if it stays where it was: a queue may have met it on the way.
            operation.wake_merge_queues_waiting_for(repo.id).await;
            renamed
        })
        .await;
    answer(renamed)
}

// ── Commit Status handlers ─────────────────────────────────────────────

#[derive(serde::Deserialize, ToSchema)]
pub struct CreateCommitStatusRequest {
    pub state: String,
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
}

/// Report one check of a commit. A branch protection rule that names the check
/// (`required_status_checks`) counts it.
///
/// POST /api/v1/repos/:owner/:name/statuses/:sha
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/statuses/{sha}",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("sha" = String, Path, description = "sha"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request, or a `context` that reads like another name", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn create_commit_status(
    State(state): State<AppState>,
    Path((_, _, sha)): Path<(String, String, String)>,
    RepoWrite {
        repo,
        actor_id: user_id,
    }: RepoWrite,
    Json(body): Json<CreateCommitStatusRequest>,
) -> impl IntoResponse {
    match rg_core::repo::service::create_commit_status(
        &state.db,
        repo.id,
        &sha,
        &body.state,
        &body.context,
        body.description.as_deref(),
        body.target_url.as_deref(),
        user_id,
    )
    .await
    {
        Ok(status) => {
            state.spawn_merges_a_status_releases(&status);
            (StatusCode::CREATED, Json(serde_json::json!(status))).into_response()
        }
        // An unknown status state is the only thing the caller can get wrong here
        // and keeps its 400; the upsert behind it is ours.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/commits/:sha/statuses
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/commits/{sha}/statuses",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("sha" = String, Path, description = "sha"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_commit_statuses(
    State(state): State<AppState>,
    Path((_, _, sha)): Path<(String, String, String)>,
    RepoRead { repo, .. }: RepoRead,
) -> impl IntoResponse {
    match rg_core::repo::service::list_commit_statuses(&state.db, repo.id, &sha).await {
        Ok(statuses) => (StatusCode::OK, Json(serde_json::json!(statuses))).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/commits/:sha/status
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/commits/{sha}/status",
    tag = "Repositories",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("sha" = String, Path, description = "sha"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_combined_status(
    State(state): State<AppState>,
    Path((_, _, sha)): Path<(String, String, String)>,
    RepoRead { repo, .. }: RepoRead,
) -> impl IntoResponse {
    match rg_core::repo::service::get_combined_status(&state.db, repo.id, &sha).await {
        Ok(combined) => (StatusCode::OK, Json(combined)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Template listing endpoints ─────────────────────────────────────────

/// GET /api/v1/repos/templates/gitignores
/// List available .gitignore templates.
#[utoipa::path(
    get,
    path = "/repos/templates/gitignores",
    tag = "Repositories",
    responses(
        (status = 200, description = "List of .gitignore template options", body = serde_json::Value),
    )
)]
pub async fn list_gitignore_templates() -> impl IntoResponse {
    let options = rg_core::repo::templates::gitignore_options();
    (StatusCode::OK, Json(serde_json::json!({ "data": options }))).into_response()
}

/// GET /api/v1/repos/templates/licenses
/// List available LICENSE templates.
#[utoipa::path(
    get,
    path = "/repos/templates/licenses",
    tag = "Repositories",
    responses(
        (status = 200, description = "List of LICENSE template options", body = serde_json::Value),
    )
)]
pub async fn list_license_templates() -> impl IntoResponse {
    let options = rg_core::repo::templates::license_options();
    (StatusCode::OK, Json(serde_json::json!({ "data": options }))).into_response()
}

/// GET /api/v1/repos/templates/readmes
/// List available README templates.
#[utoipa::path(
    get,
    path = "/repos/templates/readmes",
    tag = "Repositories",
    responses(
        (status = 200, description = "List of README template options", body = serde_json::Value),
    )
)]
pub async fn list_readme_templates() -> impl IntoResponse {
    let options = rg_core::repo::templates::readme_options();
    (StatusCode::OK, Json(serde_json::json!({ "data": options }))).into_response()
}

/// GET /api/v1/repos/templates/labels
/// List available default label sets.
#[utoipa::path(
    get,
    path = "/repos/templates/labels",
    tag = "Repositories",
    responses(
        (status = 200, description = "List of label set options", body = serde_json::Value),
    )
)]
pub async fn list_label_sets() -> impl IntoResponse {
    let options = rg_core::repo::templates::label_set_options();
    (StatusCode::OK, Json(serde_json::json!({ "data": options }))).into_response()
}

// ── Public repository listing (Explore) ───────────────────────────────

#[derive(Deserialize)]
pub struct ExploreQuery {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
}

/// GET /api/v1/repos/explore
/// List public repositories for the explore page.
#[utoipa::path(
    get,
    path = "/repos/explore",
    tag = "Repositories",
    params(
        ("page" = Option<u64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<u64>, Query, description = "Items per page (1-100)"),
    ),
    responses(
        (status = 200, description = "Paginated list of public repositories", body = PaginatedExploreRepoResponse),
    )
)]
pub async fn explore(
    State(state): State<AppState>,
    Query(params): Query<ExploreQuery>,
) -> impl IntoResponse {
    let pagination = PaginationParams {
        page: params.page.unwrap_or(1),
        per_page: params.per_page.unwrap_or(20),
    }
    .clamp();
    let offset = pagination.offset();
    let limit = pagination.limit();

    match rg_db::ops::repo_ops::list_public_paginated(&state.db, offset, limit).await {
        Ok((data, total)) => {
            // Enrich with owner names. The owner is not decoration here: the
            // client links to `/{owner_name}/{name}`, so this listing is only
            // usable if the name is the account's own.
            //
            // The two ways the lookup can end are therefore kept apart. A row
            // that is genuinely absent — the account was deleted after the
            // repository was published — answers `null`, which says "there is
            // no owner to name" and lets the client render it as such. A lookup
            // that could not run says nothing about the owner at all, so it
            // fails the response instead of inventing one: a placeholder here
            // ships a `200` the client trusts, never retries, and turns a live
            // account into an unknown one (card_f15f12e055d0).
            //
            // One round-trip for the page, not one per repository: a page of a
            // hundred public repositories used to fan out a hundred concurrent
            // lookups against the same pool.
            let owner_ids: Vec<i64> = data.iter().map(|repo| repo.owner_id).collect();
            let owners = match super::user_ref::accounts_by_id(&state.db, &owner_ids).await {
                Ok(owners) => owners,
                Err(error) => return AppError::from(error).into_response(),
            };

            let mut enriched: Vec<ExploreRepoResponse> = Vec::with_capacity(data.len());
            for repo in &data {
                let owner_name = owners.get(&repo.owner_id).map(|user| user.username.clone());
                let html_url = owner_name.as_deref().and_then(|owner| {
                    crate::html_url::Links::new(&state, owner, &repo.name).repo()
                });
                enriched.push(ExploreRepoResponse {
                    html_url,
                    id: repo.id,
                    owner_id: repo.owner_id,
                    owner_name,
                    name: repo.name.clone(),
                    description: repo.description.clone(),
                    stars_count: repo.stars_count,
                    forks_count: repo.forks_count,
                    updated_at: repo.updated_at,
                });
            }

            (
                StatusCode::OK,
                Json(PaginatedResponse::new(enriched, &pagination, total as u64)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

//! REST API handlers for repository collaborators.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::api::access_audit::{grant_actor, record_grant};
use crate::api::agent_runs::withdrawn_answer;
use crate::api::auth::AuthUser;
use crate::api::repo_access::{RepoAdmin, RepoWrite};
use crate::api::user_ref::{accounts_by_id, UserRef};
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::AppState;

// ── Request / Response types ──────────────────────────────────────────

#[derive(Deserialize)]
pub struct AddCollaboratorRequest {
    /// `user_id` / `username` / `email` — see [`UserRef`]. This endpoint was
    /// where the three-way form was first written, and it stayed here alone
    /// long enough for the organization surface to grow the numeric-only twin
    /// the shared type now removes.
    #[serde(flatten)]
    pub user: UserRef,
    /// read / write / admin
    #[serde(default = "default_permission")]
    pub permission: String,
}

fn default_permission() -> String {
    "read".to_string()
}

#[derive(Deserialize)]
pub struct UpdatePermissionRequest {
    pub permission: String,
}

/// A collaborator row, named.
///
/// The handlers used to serialize `repo_collaborators` itself, which carries a
/// `user_id` and nothing else — so the page that answers "who can push to this
/// repository" listed `#7`, and the issue page's assignee picker offered
/// "User #7" for everyone but the reader (card_73ce6d28518b). The name travels
/// with the row because the client has nowhere to look it up: there is no
/// `/users/{username}` on this instance.
///
/// `username` is `Option`, matching the organization member listing: the row,
/// not the account, is what this endpoint lists, so an id that resolves to
/// nothing has to stay visible and unnamed rather than shorten a list that
/// answers "who has access". Today the schema makes that unreachable —
/// `repo_collaborators.user_id` cascades, so a grant leaves with its account
/// (card_dd3f86fde48e) — which is why this is a shape rather than a branch
/// with a test of its own.
#[derive(Serialize)]
struct CollaboratorResponse {
    id: i64,
    repo_id: i64,
    user_id: i64,
    username: Option<String>,
    display_name: Option<String>,
    /// A bot account: the issue page warns before assigning one an issue
    /// whose author cannot write (ADR-0001 D7).
    is_bot: bool,
    /// Whose bot it is: that person acts through it for as long as it is here.
    bot_owner: Option<String>,
    permission: String,
    created_at: String,
}

impl CollaboratorResponse {
    fn new(
        row: rg_db::entities::repo_collaborator::Model,
        user: Option<&rg_db::entities::user::Model>,
        bot_owner: Option<String>,
    ) -> Self {
        Self {
            id: row.id,
            repo_id: row.repo_id,
            user_id: row.user_id,
            username: user.map(|u| u.username.clone()),
            display_name: user.and_then(|u| u.display_name.clone()),
            is_bot: user.is_some_and(|u| u.is_bot()),
            bot_owner,
            permission: row.permission,
            created_at: row.created_at.to_string(),
        }
    }
}

/// The username of the person behind each account in `users` that is a bot, by
/// the bot's id.
async fn bot_owners(
    db: &sea_orm::DatabaseConnection,
    users: impl Iterator<Item = &rg_db::entities::user::Model>,
) -> anyhow::Result<std::collections::HashMap<i64, String>> {
    let owner_of: Vec<(i64, i64)> = users
        .filter_map(|user| Some((user.id, user.bot_owner_id?)))
        .collect();
    if owner_of.is_empty() {
        return Ok(Default::default());
    }
    let ids: Vec<i64> = owner_of.iter().map(|(_, owner)| *owner).collect();
    let named = accounts_by_id(db, &ids).await?;
    Ok(owner_of
        .into_iter()
        .filter_map(|(bot, owner)| Some((bot, named.get(&owner)?.username.clone())))
        .collect())
}

/// The permission somebody is asked about having, instead of being removed.
#[derive(Deserialize)]
pub struct PermissionQuery {
    pub permission: Option<String>,
}

/// Whether a change that takes access away takes along what the person left.
#[derive(Deserialize)]
pub struct RemovalQuery {
    #[serde(default)]
    pub revoke_left_access: bool,
}

/// Tell the person whose access changed, off the request path: a row in
/// their notifications, and the live push to an open notifications page.
///
/// The grant has committed and been journalled by the time this is called, so
/// a failure is logged rather than turned into an error the granting admin
/// can do nothing about (card_9da74035521e).
fn announce_access_change(
    state: &AppState,
    repo: rg_db::entities::repository::Model,
    user_id: i64,
    actor_id: i64,
    change: rg_core::collaborator::service::AccessChange,
    permission: String,
) {
    let db = state.db_pools();
    let hub = state.notification_hub.clone();
    rg_core::task_tracker::delivery_tracker().spawn(async move {
        match rg_core::collaborator::service::notify_access_change(
            &db,
            &repo,
            user_id,
            actor_id,
            change,
            &permission,
        )
        .await
        {
            Ok(Some(row)) => {
                hub.push_notification(
                    user_id,
                    rg_core::collaborator::service::ACCESS_NOTIFICATION_TYPE,
                    serde_json::json!(row),
                )
                .await
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                repo_id = repo.id,
                user_id,
                ?change,
                error = %format!("{error:#}"),
                "access change notification was not delivered"
            ),
        }
    });
}

// ── Handlers ──────────────────────────────────────────────────────────

/// The repositories the caller was given access to.
/// GET /api/v1/users/me/collaborations
///
/// Each entry is the repository row as `GET /repos/{owner}` lists it, plus
/// `owner` and the caller's `permission`. Without it a grant was visible only
/// from the granting side, and the person given access found the repository
/// nowhere (card_d96c59297b09).
#[utoipa::path(
    get,
    path = "/users/me/collaborations",
    tag = "Collaborators",
    params(
        ("page" = Option<u64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<u64>, Query, description = "Items per page (1-100)"),
    ),
    responses(
        (status = 200, description = "The caller's collaborator grants", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_my_collaborations(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    Query(params): Query<PaginationParams>,
) -> impl IntoResponse {
    let pagination = params.clamp();
    match rg_core::collaborator::service::list_collaborations(
        &state.db,
        user_id,
        pagination.offset(),
        pagination.limit(),
    )
    .await
    {
        Ok((page, total)) => {
            let data: Vec<serde_json::Value> = page
                .into_iter()
                .map(|collaboration| {
                    let html_url = crate::html_url::Links::new(
                        &state,
                        &collaboration.owner,
                        &collaboration.repository.name,
                    )
                    .repo();
                    let mut body =
                        crate::html_url::with_html_url(collaboration.repository, html_url);
                    if let Some(fields) = body.as_object_mut() {
                        fields.insert("owner".into(), collaboration.owner.into());
                        fields.insert("permission".into(), collaboration.permission.into());
                    }
                    body
                })
                .collect();
            (
                StatusCode::OK,
                Json(PaginatedResponse::new(data, &pagination, total as u64)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// List collaborators for a repo.
/// GET /api/v1/repos/:owner/:name/collaborators
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/collaborators",
    tag = "Collaborators",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Access denied", body = serde_json::Value),
    ),
)]
pub async fn list_collaborators(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    // Who holds `admin` and `write` is not a public repository's to publish
    // (audit finding F14).
    RepoWrite { .. }: RepoWrite,
) -> impl IntoResponse {
    match rg_core::collaborator::service::list_collaborators(&state.db, &owner, &repo).await {
        Ok(collaborators) => {
            let ids: Vec<i64> = collaborators.iter().map(|row| row.user_id).collect();
            let named = match accounts_by_id(&state.db, &ids).await {
                Ok(named) => named,
                Err(e) => return AppError::from(e).into_response(),
            };
            let mut owners = match bot_owners(&state.db, named.values()).await {
                Ok(owners) => owners,
                Err(e) => return AppError::from(e).into_response(),
            };
            let response: Vec<CollaboratorResponse> = collaborators
                .into_iter()
                .map(|row| {
                    let user = named.get(&row.user_id);
                    let bot_owner = owners.remove(&row.user_id);
                    CollaboratorResponse::new(row, user, bot_owner)
                })
                .collect();
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Add a collaborator to a repo.
/// POST /api/v1/repos/:owner/:name/collaborators
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/collaborators",
    tag = "Collaborators",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
        (status = 409, description = "That user is already a collaborator", body = serde_json::Value),
    ),
)]
pub async fn add_collaborator(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    // Granting access to a repository is an admin operation on *that*
    // repository. Checking only that a token parses authorizes nothing: it lets
    // any account hand itself `admin` on any repo, private ones included.
    RepoAdmin {
        repo: repository,
        actor_id,
    }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(req): Json<AddCollaboratorRequest>,
) -> impl IntoResponse {
    // Named before the grant, so a failed lookup is a 500 from a request that
    // handed out nothing — see `access_audit`.
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let user = match req.user.resolve(&state.db).await {
        Ok(user) => user,
        // The resolver types the four ways the request itself can be wrong; the
        // lookups inside it are ours, and a failed one must not come back as
        // "no such user".
        Err(e) => return AppError::from(e).into_response(),
    };
    let bot_owner = match bot_owners(&state.db, std::iter::once(&user)).await {
        Ok(mut owners) => owners.remove(&user.id),
        Err(e) => return AppError::from(e).into_response(),
    };

    match rg_core::collaborator::service::add_collaborator(
        &state.db,
        &owner,
        &repo,
        user.id,
        req.permission,
        Some(actor_id),
    )
    .await
    {
        // The account was resolved above, so the created row is named without a
        // second lookup — and the client that just added someone by username
        // gets the same shape back that the listing carries.
        Ok(collab) => {
            record_grant(
                &state,
                &audit_actor,
                "repo.add_collaborator",
                &owner,
                &repository,
                &headers,
                serde_json::json!({
                    "added_user_id": user.id,
                    "added_username": user.username,
                    "permission": collab.permission,
                }),
            )
            .await;
            announce_access_change(
                &state,
                repository,
                user.id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Granted,
                collab.permission.clone(),
            );
            (
                StatusCode::CREATED,
                Json(CollaboratorResponse::new(collab, Some(&user), bot_owner)),
            )
                .into_response()
        }
        // An unknown permission or an already-listed user is 400; an unknown
        // repository is 404; a failed insert is a 5xx.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Update a collaborator's permission.
/// PATCH /api/v1/repos/:owner/:name/collaborators/:id
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/collaborators/{id}",
    tag = "Collaborators",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "repo_collaborators row id of the membership to \
          update (repo_collaborators.id — unlike DELETE on this path, which takes the \
          collaborator's users.id)"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          person set up here with the permission they lose (see …/left-access?permission=). \
          Default: false"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Collaborator not found", body = serde_json::Value),
    ),
)]
pub async fn update_permission(
    State(state): State<AppState>,
    Path((owner, _, id)): Path<(String, String, i64)>,
    // Both path segments used to be discarded, which left `id` — a global
    // `repo_collaborators` primary key — as the only thing the handler acted on:
    // no repository was resolved, so nothing was authorized and nothing tied the
    // row to the repo in the URL. The repo the caller holds admin on is what
    // scopes the update.
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<RemovalQuery>,
    headers: HeaderMap,
    Json(req): Json<UpdatePermissionRequest>,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let outcome = if query.revoke_left_access {
        rg_core::left_access::lower_permission(
            &state.db,
            actor_id,
            &owner,
            &repo,
            id,
            &req.permission,
        )
        .await
        .map(|(collab, revoked)| (collab, Some(revoked)))
    } else {
        rg_core::collaborator::service::update_permission(
            &state.db,
            Some(actor_id),
            repo.id,
            id,
            req.permission,
        )
        .await
        .map(|collab| (collab, None))
    };
    match outcome {
        Ok((collab, revoked)) => {
            let people =
                rg_core::left_access::who_lost_access([collab.user_id], revoked.as_deref());
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
            // One lookup for the one row this answers with. A failure here is
            // ours, not the caller's — the permission change already happened.
            let named = match accounts_by_id(&state.db, &[collab.user_id]).await {
                Ok(named) => named,
                Err(e) => return AppError::from(e).into_response(),
            };
            let bot_owner = match bot_owners(&state.db, named.values()).await {
                Ok(mut owners) => owners.remove(&collab.user_id),
                Err(e) => return AppError::from(e).into_response(),
            };
            let user = named.get(&collab.user_id);
            // A permission change is a grant change: `write` on a repository is
            // what the push gate reads, so moving someone from `read` to `write`
            // hands out exactly what `add_collaborator` does.
            record_grant(
                &state,
                &audit_actor,
                "repo.update_collaborator",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "user_id": collab.user_id,
                    "username": user.map(|user| user.username.clone()),
                    "permission": collab.permission,
                    "revoked": revoked,
                }),
            )
            .await;
            announce_access_change(
                &state,
                repo,
                collab.user_id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Changed,
                collab.permission.clone(),
            );
            withdrawn_answer(
                runs,
                with_revoked(
                    serde_json::json!(CollaboratorResponse::new(collab, user, bot_owner)),
                    revoked,
                ),
            )
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// `body` with what a change took away, if it was asked to take anything.
pub(super) fn with_revoked(
    mut body: serde_json::Value,
    revoked: Option<Vec<rg_core::left_access::Left>>,
) -> serde_json::Value {
    if let Some(revoked) = revoked {
        body["revoked"] = serde_json::json!(revoked);
    }
    body
}

/// What somebody leaves in the repository when they are removed from it, or when
/// their permission is lowered: keys, webhooks and mirrors they set up, and bots
/// of theirs.
/// GET /api/v1/repos/:owner/:name/collaborators/:id/left-access
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/collaborators/{id}/left-access",
    tag = "Collaborators",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "user id of the person (users.id, as DELETE of the \
          collaborator takes it)"),
        ("permission" = Option<String>, Query, description = "What the person would leave by \
          having this permission: read, write or admin. Default: by being removed"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working; what is `revocable` of it, \
          the change takes along with `revoke_left_access`. `unattributed`: what is there without \
          anybody's name on it, which it does not", body = serde_json::Value),
        (status = 400, description = "No such permission", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
    ),
)]
pub async fn collaborator_leftovers(
    State(state): State<AppState>,
    Path((owner, _, user_id)): Path<(String, String, i64)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    Query(query): Query<PermissionQuery>,
) -> impl IntoResponse {
    let change = match query.permission.as_deref() {
        Some(permission) => {
            if let Err(error) = rg_core::collaborator::service::check_permission(permission) {
                return AppError::from(error).into_response();
            }
            rg_core::left_access::Change::Permission(permission)
        }
        None => rg_core::left_access::Change::Removed,
    };
    let place = rg_core::left_access::Place::Repository {
        namespace: &owner,
        repo: &repo,
    };
    let found = match rg_core::left_access::find(&state.db, place, user_id, change).await {
        Ok(found) => found,
        Err(e) => return AppError::from(e).into_response(),
    };
    // Who administers the repository need not be in its organization.
    let org_id = repo.org_id.filter(|_| found.names_members());
    let Some(org_id) = org_id else {
        return Json(found).into_response();
    };
    let may_see = match rg_db::ops::org_ops::get_org(&state.db, org_id).await {
        Ok(Some(org)) => super::orgs::may_see_org(&state.db, &org, Some(actor_id)).await,
        Ok(None) => Ok(false),
        Err(e) => Err(AppError::from(e)),
    };
    match may_see {
        Ok(true) => Json(found).into_response(),
        Ok(false) => Json(found.without_members()).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Remove a collaborator from a repo.
/// DELETE /api/v1/repos/:owner/:name/collaborators/:id
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/collaborators/{id}",
    tag = "Collaborators",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "user id of the collaborator to remove (users.id — \
          unlike PATCH on this path, which takes the repo_collaborators row id)"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          person left here (see …/left-access). Default: false"),
    ),
    responses(
        (status = 200, description = "Removed, with `revoke_left_access`: `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 204, description = "Removed"),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Collaborator not found", body = serde_json::Value),
    ),
)]
pub async fn remove_collaborator(
    State(state): State<AppState>,
    Path((owner, _, user_id)): Path<(String, String, i64)>,
    // Revoking access is the same admin operation as granting it — without this
    // any account could strip the collaborators off someone else's repository.
    // The repo the check was about is also what scopes the delete, exactly as in
    // `update_permission`; re-resolving it from the path would be a second
    // lookup that could disagree with the one the authorization used.
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<RemovalQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    // Named *before* the delete: this path takes a `users.id` and nothing else,
    // so once the membership row is gone the journal would have only the number
    // back — which is the half of the entry a reader actually needs.
    let removed = match accounts_by_id(&state.db, &[user_id]).await {
        Ok(named) => named.get(&user_id).map(|user| user.username.clone()),
        Err(error) => return AppError::from(error).into_response(),
    };
    let outcome = if query.revoke_left_access {
        rg_core::left_access::remove_collaborator(&state.db, actor_id, &owner, &repo, user_id)
            .await
            .map(Some)
    } else {
        rg_core::collaborator::service::remove_collaborator(
            &state.db,
            Some(actor_id),
            repo.id,
            user_id,
        )
        .await
        .map(|()| None)
    };
    match outcome {
        Ok(revoked) => {
            state.notification_hub.access_changed();
            let people = rg_core::left_access::who_lost_access([user_id], revoked.as_deref());
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
            record_grant(
                &state,
                &audit_actor,
                "repo.remove_collaborator",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "removed_user_id": user_id,
                    "removed_username": removed,
                    "revoked": revoked,
                }),
            )
            .await;
            announce_access_change(
                &state,
                repo,
                user_id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Revoked,
                String::new(),
            );
            withdrawn_answer(
                runs,
                match revoked {
                    Some(revoked) => serde_json::json!({ "revoked": revoked }),
                    None => serde_json::Value::Null,
                },
            )
        }
        // A delete that matched nothing is a 404, not a 204: this path takes a
        // `users.id` while `PATCH` on the identical URL takes the row id, and
        // passing the wrong one has to be visible. Everything else here is
        // ours — the repo was resolved and authorized above — so a failed
        // delete stays a 5xx rather than an accusation aimed at the client.
        Err(e) => AppError::from(e).into_response(),
    }
}

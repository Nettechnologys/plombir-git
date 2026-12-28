//! Repository Mirror REST API.
//!
//! POST   /api/v1/repos/:owner/:name/mirror       — create mirror
//! GET    /api/v1/repos/:owner/:name/mirror       — get mirror status
//! PATCH  /api/v1/repos/:owner/:name/mirror       — update mirror settings
//! DELETE /api/v1/repos/:owner/:name/mirror       — delete mirror
//! POST   /api/v1/repos/:owner/:name/mirror/sync  — manual sync trigger
//!
//! Repository administration, so `RepoAdmin` on every verb, like the push
//! mirror's. A pass fetches `+refs/heads/*` with `--prune` into the served
//! repository: every branch is force-moved to the upstream's history and the
//! ones the upstream lacks are deleted, and none of that goes through branch
//! protection, which guards receive-pack and the web edits. Once a mirror
//! exists the repository refuses pushes from everyone. Under `RepoWrite` a
//! collaborator could point the mirror at their own upstream and rewrite a
//! protected `main` (card_b42563679dd3).

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::access_audit::{grant_actor, record_grant};
use crate::api::repo_access::RepoAdmin;
use crate::error::AppError;
use crate::AppState;

/// What a write did to the credential the mirror pulls with.
///
/// The twin of the webhook's, and the reason both exist: this one is somebody
/// else's password or access token, handed to this server. "The mirror was
/// updated" does not distinguish changing the sync interval from replacing the
/// credential (card_c0a0339b7191).
fn credential_change(supplied: Option<&String>) -> &'static str {
    match supplied {
        None => "unchanged",
        Some(value) if value.is_empty() => "cleared",
        Some(_) => "replaced",
    }
}

/// A mirror as the API reports it.
///
/// The entity behind it carries `password_encrypted` — the credential for the
/// remote — and serializing the row wholesale handed that to every caller of
/// every mirror endpoint. Nothing outside the sync worker has any business
/// seeing it, so the wire shape is spelled out by hand: what the settings form
/// needs is *whether* a password is stored, not what it is.
#[derive(Serialize, ToSchema)]
pub struct MirrorResponse {
    pub id: i64,
    pub repo_id: i64,
    pub url: String,
    /// Username for the remote, if the mirror authenticates.
    pub username: Option<String>,
    /// Whether a password is stored for the remote. The value itself never
    /// leaves the server.
    pub has_credentials: bool,
    pub sync_interval_seconds: i64,
    pub next_sync_at: Option<DateTime<Utc>>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_sync_error: Option<String>,
    /// `active` / `inactive` is the operator's switch; `error` means the last
    /// pass failed — the mirror is still scheduled, and `last_sync_error` says
    /// why.
    pub status: String,
    /// A sync is under way. How it went is in `last_sync_at` and
    /// `last_sync_error` once this is `false`. Until then the mirror cannot be
    /// deleted.
    pub syncing: bool,
    /// The account that configured it; `null` where that was not recorded or
    /// the account is gone.
    pub created_by_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl MirrorResponse {
    fn new(m: rg_db::entities::mirror::Model, syncing: bool) -> Self {
        Self {
            id: m.id,
            repo_id: m.repo_id,
            url: m.url,
            username: m.username,
            has_credentials: m.password_encrypted.is_some(),
            sync_interval_seconds: m.sync_interval_seconds,
            next_sync_at: m.next_sync_at.map(Into::into),
            last_sync_at: m.last_sync_at,
            last_sync_error: m.last_sync_error,
            status: m.status,
            syncing,
            created_by_id: m.created_by_id,
            created_at: m.created_at,
            updated_at: m.updated_at,
        }
    }
}

/// Request body for creating/updating a mirror.
#[derive(Deserialize, ToSchema)]
pub struct CreateMirrorRequest {
    /// The remote to mirror. A credential written into the URL
    /// (`https://user:token@host/repo.git`) is moved into `username` +
    /// the encrypted password column and does not stay in the stored URL, so
    /// `url` here and the `url` in the response need not be byte-identical.
    /// A URL with a `user@` and no password is refused: nothing in it says
    /// whether that is a login name or a token.
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Password or access token for the remote. Encrypted before storage and
    /// handed to the `git` subprocess only for the duration of a sync.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default = "default_interval")]
    pub sync_interval_seconds: i64,
}

fn default_interval() -> i64 {
    86400
}

/// Request body for updating a mirror.
#[derive(Deserialize, ToSchema)]
pub struct UpdateMirrorRequest {
    /// Replacement remote. Same credential handling as on create.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Replacement username. An empty string clears it; omitting the field
    /// leaves it as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Replacement password or access token. An empty string clears the stored
    /// credential; omitting the field leaves it as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_interval_seconds: Option<i64>,
    /// The mirror's on/off switch: `active` or `inactive`. Only `inactive`
    /// stops the scheduled sweep from picking the mirror up — a mirror whose
    /// last pass failed reads back as `error` here and keeps being retried, so
    /// `error` is reported, never accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// POST /api/v1/repos/{owner}/{name}/mirror
///
/// Create a mirror for the repository to periodically sync from a remote URL.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/mirror",
    tag = "Mirrors",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body = CreateMirrorRequest,
    responses(
        (status = 201, description = "Mirror created", body = MirrorResponse),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Administration access denied", body = serde_json::Value),
        (status = 409, description = "This repository already has a mirror", body = serde_json::Value),
    ),
)]
pub async fn create_mirror(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<CreateMirrorRequest>,
) -> impl IntoResponse {
    // Resolved before the write: a stored credential with no author in the
    // journal is the state this phase is about.
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    match rg_core::mirror::service::create_mirror(
        &state.db,
        Some(actor_id),
        repo.id,
        body.url,
        body.username,
        body.password,
        body.sync_interval_seconds,
        state.mirror_transport_policy,
        &state.encryption_key,
    )
    .await
    {
        Ok(mirror) => {
            // The stored URL, which `split_url_credentials` has already emptied
            // of any credential the caller typed into it, and whether one is
            // held separately. Never the password and never
            // `password_encrypted`.
            record_grant(
                &state,
                &audit_actor,
                "repo.mirror_create",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "source_url": mirror.url,
                    "username": mirror.username,
                    "has_credential": mirror.password_encrypted.is_some(),
                }),
            )
            .await;
            // Nothing is at a mirror that was not there.
            (
                StatusCode::CREATED,
                Json(MirrorResponse::new(mirror, false)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/{owner}/{name}/mirror
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/mirror",
    tag = "Mirrors",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = MirrorResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Administration access denied", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn get_mirror(
    State(state): State<AppState>,
    // Administration, not read access: a mirror is repository
    // *administration*, not repository content. The reply names the remote and
    // its username and says whether a credential is stored — under `RepoRead` a
    // public repo handed all of that to anonymous callers. The other four verbs
    // on this resource require the same, and the settings UI that consumes this
    // endpoint lives behind the same door.
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    // Before the mirror: a pass that ends in between has its outcome on it.
    let syncing = match rg_core::mirror::service::is_syncing(&state.db, repo.id).await {
        Ok(syncing) => syncing,
        Err(e) => return AppError::from(e).into_response(),
    };
    match rg_core::mirror::service::get_mirror(&state.db, repo.id).await {
        Ok(Some(mirror)) => {
            (StatusCode::OK, Json(MirrorResponse::new(mirror, syncing))).into_response()
        }
        Ok(None) => AppError::not_found("no mirror configured for this repository").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// PATCH /api/v1/repos/{owner}/{name}/mirror
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/mirror",
    tag = "Mirrors",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body = UpdateMirrorRequest,
    responses(
        (status = 200, description = "Updated", body = MirrorResponse),
        (status = 400, description = "Unknown `status` value", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Administration access denied", body = serde_json::Value),
        (status = 404, description = "No mirror configured", body = serde_json::Value),
    ),
)]
pub async fn update_mirror(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<UpdateMirrorRequest>,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    // Read off the request, because the stored row cannot answer it: the
    // ciphertext differs on every write of the same credential, so comparing
    // before and after says "replaced" even when nothing was.
    let credential = credential_change(body.password.as_ref());
    let syncing = match rg_core::mirror::service::is_syncing(&state.db, repo.id).await {
        Ok(syncing) => syncing,
        Err(e) => return AppError::from(e).into_response(),
    };

    match rg_core::mirror::service::update_mirror(
        &state.db,
        Some(actor_id),
        repo.id,
        body.url,
        body.username,
        body.password,
        body.sync_interval_seconds,
        body.status,
        state.mirror_transport_policy,
        &state.encryption_key,
    )
    .await
    {
        Ok(mirror) => {
            record_grant(
                &state,
                &audit_actor,
                "repo.mirror_update",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "source_url": mirror.url,
                    "username": mirror.username,
                    "has_credential": mirror.password_encrypted.is_some(),
                    "credential": credential,
                }),
            )
            .await;
            (StatusCode::OK, Json(MirrorResponse::new(mirror, syncing))).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/repos/{owner}/{name}/mirror
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/mirror",
    tag = "Mirrors",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Administration access denied", body = serde_json::Value),
        (status = 404, description = "No mirror configured", body = serde_json::Value),
        (status = 409, description = "A sync pass is in flight", body = serde_json::Value),
    ),
)]
pub async fn delete_mirror(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    // Read before the delete: after it there is no row left to say which remote
    // this repository was pulling from, or that a credential stopped being held.
    let existing = match rg_core::mirror::service::get_mirror(&state.db, repo.id).await {
        Ok(mirror) => mirror,
        Err(e) => return AppError::from(e).into_response(),
    };

    match rg_core::mirror::service::delete_mirror(
        &state.db,
        Some(actor_id),
        repo.id,
        &state.repo_root,
    )
    .await
    {
        Ok(()) => {
            if let Some(mirror) = existing {
                record_grant(
                    &state,
                    &audit_actor,
                    "repo.mirror_delete",
                    &owner,
                    &repo,
                    &headers,
                    serde_json::json!({
                        "source_url": mirror.url,
                        "username": mirror.username,
                        "has_credential": mirror.password_encrypted.is_some(),
                    }),
                )
                .await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// POST /api/v1/repos/{owner}/{name}/mirror/sync
///
/// Begin a mirror sync and answer at once: it can take hours. The mirror
/// is `syncing` until it is over; `last_sync_at` and `last_sync_error` then say
/// how it went.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/mirror/sync",
    tag = "Mirrors",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Sync begun; it goes on after the answer", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Administration access denied", body = serde_json::Value),
        (status = 404, description = "No mirror configured", body = serde_json::Value),
        (status = 409, description = "The mirror is switched off, or is being synced already", body = serde_json::Value),
        (status = 503, description = "The server is being stopped", body = serde_json::Value),
    ),
)]
pub async fn trigger_mirror_sync(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    let hooks = state.post_push_context();
    let begun = rg_core::blocking::stopped_by(
        state.stopping.clone(),
        rg_core::mirror::service::trigger_sync(
            &state.db,
            repo.id,
            &state.repo_root,
            state.mirror_transport_policy,
            &state.encryption_key,
            &state.storage_limits,
            Some(&hooks),
        ),
    )
    .await;
    match begun {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"status": "sync_triggered"})),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

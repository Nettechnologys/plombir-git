//! Webhook REST API endpoints.
//!
//! Every repository endpoint here is repository *administration*: a webhook carries the
//! delivery target and the HMAC key Plombir Git signs deliveries with, exactly
//! like a deploy key or a CI secret. So all seven verbs — reads included — sit
//! behind the [`RepoAdmin`] extractor, the same door `api::deploy_keys` and
//! `api::ci_secrets` use. They previously stopped at
//! `extract_user_id`, which is authentication, not authorization: any account
//! with a valid token could read — and rewrite — the webhooks of any
//! repository, private ones included, and the reply handed over the raw
//! `secret` with them.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::access_audit::{grant_actor, record_grant};
use crate::api::admin::InstanceAdmin;
use crate::api::orgs::OrgAdmin;
use crate::api::repo_access::RepoAdmin;
use crate::error::AppError;
use crate::AppState;

/// What a write did to the webhook's signing secret.
///
/// Rotation is the quiet event and the reason this is a field of its own: the
/// receiver keeps verifying signatures either way, and a webhook that starts
/// being signed with a different key looks, from the outside, exactly like one
/// that had its description edited. "The webhook was updated" does not say
/// which happened (card_c0a0339b7191).
fn secret_change(supplied: Option<&String>) -> &'static str {
    match supplied {
        None => "unchanged",
        Some(value) if value.is_empty() => "cleared",
        Some(_) => "replaced",
    }
}

// ── Wire types ────────────────────────────────────────────────────────────

/// A webhook as the API reports it.
///
/// The entity behind it carries `secret` — the key every delivery's
/// `X-Hub-Signature-256` is computed with — and serializing the row wholesale
/// handed that key to every caller of every webhook endpoint. A reader of it
/// can forge deliveries at will, so the wire shape is spelled out by hand: what
/// the settings form needs is *whether* a secret is stored, not what it is.
/// (Same treatment as `MirrorResponse` gives the mirror password.)
#[derive(Serialize, ToSchema)]
pub struct WebhookResponse {
    pub id: i64,
    pub repo_id: i64,
    pub scope_kind: String,
    pub scope_id: i64,
    pub url: String,
    pub content_type: String,
    /// Whether an HMAC secret is configured. The value itself never leaves the
    /// server — write a new one to replace it.
    pub has_secret: bool,
    pub active: bool,
    pub events: String,
    /// The account that configured it; `null` where that was not recorded or
    /// the account is gone.
    pub created_by_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<rg_db::entities::webhook::Model> for WebhookResponse {
    fn from(hook: rg_db::entities::webhook::Model) -> Self {
        Self {
            id: hook.id,
            repo_id: hook.repo_id,
            scope_kind: hook.scope_kind,
            scope_id: hook.scope_id,
            url: hook.url,
            content_type: hook.content_type,
            has_secret: hook.secret_encrypted.is_some_and(|s| !s.is_empty()),
            active: hook.active,
            events: hook.events,
            created_by_id: hook.created_by_id,
            created_at: hook.created_at,
            updated_at: hook.updated_at,
        }
    }
}

/// The part of a webhook URL the audit log keeps: `scheme://host[:port]`,
/// with a default port left out and no userinfo. The path and query are not
/// kept because they can be the receiver's bearer secret (incoming-webhook
/// URLs, `?token=`), and an audit row outlives the hook and goes into backups
/// and exports. `None` when the URL does not parse.
fn audit_origin(url: &str) -> Option<String> {
    let uri: axum::http::Uri = url.trim().parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    // `host()` is the authority without userinfo; an IPv6 host keeps its
    // brackets.
    let host = uri.host()?.to_ascii_lowercase();
    let default_port = matches!(
        (scheme.as_str(), uri.port_u16()),
        ("https", Some(443)) | ("http", Some(80))
    );
    Some(match uri.port_u16() {
        Some(port) if !default_port => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    })
}

// ── Handlers ──────────────────────────────────────────────────────────────

/// List webhooks for a repo.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/hooks",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = [WebhookResponse]),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
    ),
)]
pub async fn list_webhooks(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    match rg_core::webhook::service::list_webhooks(&state.db, repo.id).await {
        Ok(hooks) => {
            let body: Vec<WebhookResponse> = hooks.into_iter().map(WebhookResponse::from).collect();
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Create a webhook.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/hooks",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = WebhookResponse),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
    ),
)]
pub async fn create_webhook(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::CreateWebhookRequest>,
) -> impl IntoResponse {
    // Resolved before the write, not after: a webhook secret that exists with
    // no author in the journal is the state this phase is about.
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    match rg_core::webhook::service::create_webhook(
        &state.db,
        Some(actor_id),
        repo.id,
        &body,
        &state.encryption_key,
        state.webhook_transport_policy,
    )
    .await
    {
        Ok(hook) => {
            // Where deliveries go, what they are sent for, and whether they
            // carry a signature at all. Never the secret, never
            // `secret_encrypted` (the ciphertext is the secret to anyone
            // holding the instance key), and only the origin of the URL: its
            // path or query can be the bearer secret of the receiver.
            record_grant(
                &state,
                &audit_actor,
                "repo.webhook_create",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "webhook_id": hook.id,
                    "webhook_origin": audit_origin(&hook.url),
                    "events": hook.events,
                    "has_secret": hook.secret_encrypted.is_some(),
                }),
            )
            .await;
            (StatusCode::CREATED, Json(WebhookResponse::from(hook))).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Get a webhook by id.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/hooks/{id}",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = WebhookResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn get_webhook(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    match webhook_in_repo(&state.db, repo.id, id).await {
        Ok(hook) => (StatusCode::OK, Json(WebhookResponse::from(hook))).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Update a webhook.
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/hooks/{id}",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = WebhookResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn update_webhook(
    State(state): State<AppState>,
    Path((owner, _, id)): Path<(String, String, i64)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::UpdateWebhookRequest>,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let existing = match webhook_in_repo(&state.db, repo.id, id).await {
        Ok(hook) => hook,
        Err(e) => return e.into_response(),
    };
    // Read off the request, because the stored row cannot answer it: the
    // ciphertext differs on every write of the same secret, so comparing before
    // and after says "replaced" even when nothing was.
    let secret = secret_change(body.secret.as_ref());

    match rg_core::webhook::service::update_webhook(
        &state.db,
        None,
        &existing,
        &body,
        &state.encryption_key,
        state.webhook_transport_policy,
    )
    .await
    {
        Ok(hook) => {
            record_grant(
                &state,
                &audit_actor,
                "repo.webhook_update",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "webhook_id": hook.id,
                    "webhook_origin": audit_origin(&hook.url),
                    // Moving deliveries elsewhere is what a review looks for.
                    "url_changed": hook.url != existing.url,
                    "previous_webhook_origin": (hook.url != existing.url)
                        .then(|| audit_origin(&existing.url))
                        .flatten(),
                    "events": hook.events,
                    "has_secret": hook.secret_encrypted.is_some(),
                    "secret": secret,
                }),
            )
            .await;
            (StatusCode::OK, Json(WebhookResponse::from(hook))).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Delete a webhook.
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/hooks/{id}",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn delete_webhook(
    State(state): State<AppState>,
    Path((owner, _, id)): Path<(String, String, i64)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let existing = match webhook_in_repo(&state.db, repo.id, id).await {
        Ok(hook) => hook,
        Err(e) => return e.into_response(),
    };

    match rg_core::webhook::service::delete_webhook(&state.db, None, id).await {
        Ok(true) => {
            // Read off the row before it went: "webhook #4 was removed" tells a
            // review neither where it delivered nor whether a signing key just
            // stopped existing.
            record_grant(
                &state,
                &audit_actor,
                "repo.webhook_delete",
                &owner,
                &repo,
                &headers,
                serde_json::json!({
                    "webhook_id": existing.id,
                    "webhook_origin": audit_origin(&existing.url),
                    "events": existing.events,
                    "has_secret": existing.secret_encrypted.is_some(),
                }),
            )
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({"message": "webhook deleted"})),
            )
                .into_response()
        }
        // "webhook deleted" is a statement about this request. The scoping
        // lookup above ran in a statement of its own, so a concurrent delete
        // can have taken the row in between — that request deleted it, this
        // one did not.
        Ok(false) => AppError::not_found("webhook not found").into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// List recent deliveries for a webhook.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/hooks/{id}/deliveries",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn list_deliveries(
    State(state): State<AppState>,
    Path((_, _, id)): Path<(String, String, i64)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    if let Err(e) = webhook_in_repo(&state.db, repo.id, id).await {
        return e.into_response();
    }

    match rg_core::webhook::service::list_deliveries(&state.db, id).await {
        Ok(deliveries) => (StatusCode::OK, Json(serde_json::json!(deliveries))).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Redeliver a webhook.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/hooks/{id}/deliveries/{delivery_id}/redeliver",
    tag = "Webhooks",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
        ("delivery_id" = i64, Path, description = "delivery_id"),
    ),
    responses(
        (status = 200, description = "Redelivery triggered", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Repository admin access required", body = serde_json::Value),
        (status = 404, description = "Not found", body = serde_json::Value),
    ),
)]
pub async fn redeliver(
    State(state): State<AppState>,
    Path((_, _, id, delivery_id)): Path<(String, String, i64, i64)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    let hook = match webhook_in_repo(&state.db, repo.id, id).await {
        Ok(hook) => hook,
        Err(e) => return e.into_response(),
    };

    if let Err(e) = delivery_in_webhook(&state.db, hook.id, delivery_id).await {
        return e.into_response();
    }

    match rg_core::webhook::service::redeliver(
        &rg_core::db::Db::new(state.db.clone(), state.db_write.clone()),
        delivery_id,
    )
    .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"message": "redelivery triggered"})),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Organization and instance hooks ──────────────────────────────────────

#[derive(Clone, Copy)]
struct ScopeRef<'a> {
    kind: &'a str,
    id: i64,
    name: &'a str,
}

async fn list_scope(state: &AppState, kind: &str, id: i64) -> Response {
    match rg_core::webhook::service::list_scoped_webhooks(&state.db, kind, id).await {
        Ok(hooks) => (
            StatusCode::OK,
            Json(
                hooks
                    .into_iter()
                    .map(WebhookResponse::from)
                    .collect::<Vec<_>>(),
            ),
        )
            .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

async fn record_scope_change(
    state: &AppState,
    actor: &rg_core::audit::AuditActor,
    scope: ScopeRef<'_>,
    action: &str,
    headers: &HeaderMap,
    hook: &rg_db::entities::webhook::Model,
    previous: Option<&rg_db::entities::webhook::Model>,
) {
    let mut details = serde_json::json!({
        "webhook_id": hook.id,
        "webhook_origin": audit_origin(&hook.url),
        "events": hook.events,
        "has_secret": hook.secret_encrypted.is_some(),
    });
    if let Some(previous) = previous {
        let moved = previous.url != hook.url;
        details["url_changed"] = moved.into();
        details["previous_webhook_origin"] =
            moved.then(|| audit_origin(&previous.url)).flatten().into();
    }
    rg_core::audit::record(
        &state.db,
        actor,
        action,
        Some(scope.kind),
        Some(scope.id),
        Some(scope.name),
        Some(headers),
        Some(details),
    )
    .await;
}

async fn create_scope(
    state: &AppState,
    kind: &str,
    id: i64,
    name: &str,
    actor_id: i64,
    headers: &HeaderMap,
    body: &rg_core::webhook::service::CreateWebhookRequest,
) -> Response {
    let actor = match grant_actor(state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    match rg_core::webhook::service::create_scoped_webhook(
        &state.db,
        Some(actor_id),
        kind,
        id,
        body,
        &state.encryption_key,
        state.webhook_transport_policy,
    )
    .await
    {
        Ok(hook) => {
            record_scope_change(
                state,
                &actor,
                ScopeRef { kind, id, name },
                "webhook.create",
                headers,
                &hook,
                None,
            )
            .await;
            (StatusCode::CREATED, Json(WebhookResponse::from(hook))).into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

/// Whom a write to a hook of the instance is made for: the right to it is asked for
/// once more by the write itself.
fn instance_administrator(scope_kind: &str, actor_id: i64) -> Option<i64> {
    (scope_kind == "system").then_some(actor_id)
}

async fn update_scope(
    state: &AppState,
    scope: ScopeRef<'_>,
    actor_id: i64,
    hook_id: i64,
    headers: &HeaderMap,
    body: &rg_core::webhook::service::UpdateWebhookRequest,
) -> Response {
    let actor = match grant_actor(state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let existing = match webhook_in_scope(&state.db, scope.kind, scope.id, hook_id).await {
        Ok(hook) => hook,
        Err(error) => return error.into_response(),
    };
    match rg_core::webhook::service::update_webhook(
        &state.db,
        instance_administrator(scope.kind, actor_id),
        &existing,
        body,
        &state.encryption_key,
        state.webhook_transport_policy,
    )
    .await
    {
        Ok(hook) => {
            record_scope_change(
                state,
                &actor,
                scope,
                "webhook.update",
                headers,
                &hook,
                Some(&existing),
            )
            .await;
            (StatusCode::OK, Json(WebhookResponse::from(hook))).into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

async fn delete_scope(
    state: &AppState,
    kind: &str,
    scope_id: i64,
    name: &str,
    actor_id: i64,
    hook_id: i64,
    headers: &HeaderMap,
) -> Response {
    let actor = match grant_actor(state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let hook = match webhook_in_scope(&state.db, kind, scope_id, hook_id).await {
        Ok(hook) => hook,
        Err(error) => return error.into_response(),
    };
    match rg_core::webhook::service::delete_webhook(
        &state.db,
        instance_administrator(kind, actor_id),
        hook_id,
    )
    .await
    {
        Ok(true) => {
            record_scope_change(
                state,
                &actor,
                ScopeRef {
                    kind,
                    id: scope_id,
                    name,
                },
                "webhook.delete",
                headers,
                &hook,
                None,
            )
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({"message": "webhook deleted"})),
            )
                .into_response()
        }
        Ok(false) => AppError::not_found("webhook not found").into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

async fn deliveries_scope(state: &AppState, kind: &str, scope_id: i64, hook_id: i64) -> Response {
    if let Err(error) = webhook_in_scope(&state.db, kind, scope_id, hook_id).await {
        return error.into_response();
    }
    match rg_core::webhook::service::list_deliveries(&state.db, hook_id).await {
        Ok(deliveries) => (StatusCode::OK, Json(deliveries)).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

async fn redeliver_scope(
    state: &AppState,
    kind: &str,
    scope_id: i64,
    hook_id: i64,
    delivery_id: i64,
) -> Response {
    if let Err(error) = webhook_in_scope(&state.db, kind, scope_id, hook_id).await {
        return error.into_response();
    }
    if let Err(error) = delivery_in_webhook(&state.db, hook_id, delivery_id).await {
        return error.into_response();
    }
    match rg_core::webhook::service::redeliver(&state.db_pools(), delivery_id).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"message": "redelivery triggered"})),
        )
            .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(get, path = "/orgs/{name}/hooks", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_list(State(state): State<AppState>, OrgAdmin { org, .. }: OrgAdmin) -> Response {
    list_scope(&state, "org", org.id).await
}

#[utoipa::path(post, path = "/orgs/{name}/hooks", tag = "Webhooks", request_body(content = serde_json::Value), responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_create(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::CreateWebhookRequest>,
) -> Response {
    create_scope(&state, "org", org.id, &org.name, actor_id, &headers, &body).await
}

#[utoipa::path(get, path = "/orgs/{name}/hooks/{id}", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_get(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_, hook_id)): Path<(String, i64)>,
) -> Response {
    match webhook_in_scope(&state.db, "org", org.id, hook_id).await {
        Ok(hook) => (StatusCode::OK, Json(WebhookResponse::from(hook))).into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(patch, path = "/orgs/{name}/hooks/{id}", tag = "Webhooks", request_body(content = serde_json::Value), responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_update(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Path((_, hook_id)): Path<(String, i64)>,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::UpdateWebhookRequest>,
) -> Response {
    update_scope(
        &state,
        ScopeRef {
            kind: "org",
            id: org.id,
            name: &org.name,
        },
        actor_id,
        hook_id,
        &headers,
        &body,
    )
    .await
}

#[utoipa::path(delete, path = "/orgs/{name}/hooks/{id}", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_delete(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Path((_, hook_id)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Response {
    delete_scope(
        &state, "org", org.id, &org.name, actor_id, hook_id, &headers,
    )
    .await
}

#[utoipa::path(get, path = "/orgs/{name}/hooks/{id}/deliveries", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_deliveries(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_, hook_id)): Path<(String, i64)>,
) -> Response {
    deliveries_scope(&state, "org", org.id, hook_id).await
}

#[utoipa::path(post, path = "/orgs/{name}/hooks/{id}/deliveries/{delivery_id}/redeliver", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn org_redeliver(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_, hook_id, delivery_id)): Path<(String, i64, i64)>,
) -> Response {
    redeliver_scope(&state, "org", org.id, hook_id, delivery_id).await
}

#[utoipa::path(get, path = "/admin/hooks", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_list(State(state): State<AppState>, _: InstanceAdmin) -> Response {
    list_scope(&state, "system", 0).await
}

#[utoipa::path(post, path = "/admin/hooks", tag = "Webhooks", request_body(content = serde_json::Value), responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_create(
    State(state): State<AppState>,
    InstanceAdmin(actor_id): InstanceAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::CreateWebhookRequest>,
) -> Response {
    create_scope(&state, "system", 0, "instance", actor_id, &headers, &body).await
}

#[utoipa::path(get, path = "/admin/hooks/{id}", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_get(
    State(state): State<AppState>,
    _: InstanceAdmin,
    Path(hook_id): Path<i64>,
) -> Response {
    match webhook_in_scope(&state.db, "system", 0, hook_id).await {
        Ok(hook) => (StatusCode::OK, Json(WebhookResponse::from(hook))).into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(patch, path = "/admin/hooks/{id}", tag = "Webhooks", request_body(content = serde_json::Value), responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_update(
    State(state): State<AppState>,
    InstanceAdmin(actor_id): InstanceAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Path(hook_id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<rg_core::webhook::service::UpdateWebhookRequest>,
) -> Response {
    update_scope(
        &state,
        ScopeRef {
            kind: "system",
            id: 0,
            name: "instance",
        },
        actor_id,
        hook_id,
        &headers,
        &body,
    )
    .await
}

#[utoipa::path(delete, path = "/admin/hooks/{id}", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_delete(
    State(state): State<AppState>,
    InstanceAdmin(actor_id): InstanceAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Path(hook_id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    delete_scope(&state, "system", 0, "instance", actor_id, hook_id, &headers).await
}

#[utoipa::path(get, path = "/admin/hooks/{id}/deliveries", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_deliveries(
    State(state): State<AppState>,
    _: InstanceAdmin,
    Path(hook_id): Path<i64>,
) -> Response {
    deliveries_scope(&state, "system", 0, hook_id).await
}

#[utoipa::path(post, path = "/admin/hooks/{id}/deliveries/{delivery_id}/redeliver", tag = "Webhooks", responses((status = 200, description = "Success"), (status = 401, description = "Authentication required"), (status = 403, description = "Scope administrator required"), (status = 404, description = "Not found")))]
pub async fn system_redeliver(
    State(state): State<AppState>,
    _: InstanceAdmin,
    Path((hook_id, delivery_id)): Path<(i64, i64)>,
) -> Response {
    redeliver_scope(&state, "system", 0, hook_id, delivery_id).await
}

// ── Helpers ───────────────────────────────────────────────────────────────

/// Fetch a webhook and re-anchor it to the repository the caller was authorized
/// for.
///
/// `{id}` is a global `webhooks` primary key, so being an admin of one
/// repository must not reach another one's rows. A mismatch answers 404, not
/// 403: a 403 would still confirm the id exists, which is most of what an
/// id-walking caller wants to learn.
async fn webhook_in_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    webhook_id: i64,
) -> Result<rg_db::entities::webhook::Model, AppError> {
    match rg_core::webhook::service::get_webhook(db, webhook_id).await {
        Ok(Some(hook)) if hook.repo_id == repo_id && hook.scope_kind == "repo" => Ok(hook),
        Ok(Some(_)) | Ok(None) => Err(AppError::not_found("webhook not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

async fn webhook_in_scope(
    db: &DatabaseConnection,
    scope_kind: &str,
    scope_id: i64,
    webhook_id: i64,
) -> Result<rg_db::entities::webhook::Model, AppError> {
    match rg_core::webhook::service::get_webhook(db, webhook_id).await {
        Ok(Some(hook)) if hook.scope_kind == scope_kind && hook.scope_id == scope_id => Ok(hook),
        Ok(Some(_)) | Ok(None) => Err(AppError::not_found("webhook not found")),
        Err(error) => Err(AppError::from(error)),
    }
}

/// Fetch a delivery and re-anchor it to the webhook the caller was authorized
/// for.
///
/// `{delivery_id}` is a global `webhook_deliveries` primary key, so being an
/// admin of one repository must not replay another one's deliveries. The anchor
/// is the webhook rather than the repository because that is the row the id
/// hangs off — [`webhook_in_repo`] has already tied that webhook to the
/// repository, so the two checks chain into the same guarantee.
///
/// A mismatch answers 404 for the same reason [`webhook_in_repo`] does.
///
/// Spelled as a named helper rather than inline in `redeliver`: an inline
/// `delivery.webhook_id == hook.id` is invisible to `global_id_anchor_guard`,
/// so the next delivery route could drop it and still ship green.
async fn delivery_in_webhook(
    db: &DatabaseConnection,
    webhook_id: i64,
    delivery_id: i64,
) -> Result<rg_db::entities::webhook_delivery::Model, AppError> {
    match rg_core::webhook::service::get_delivery(db, delivery_id).await {
        Ok(Some(delivery)) if delivery.webhook_id == webhook_id => Ok(delivery),
        Ok(Some(_)) | Ok(None) => Err(AppError::not_found("delivery not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

#[cfg(test)]
mod audit_origin_tests {
    use super::audit_origin;

    /// L31: the audit log keeps where deliveries go, never what in the URL can
    /// be a credential.
    #[test]
    fn the_origin_drops_userinfo_path_query_and_default_ports() {
        assert_eq!(
            audit_origin("https://user:pass@hooks.example.com/services/T/B/SECRET?token=X")
                .as_deref(),
            Some("https://hooks.example.com")
        );
        assert_eq!(
            audit_origin("https://hooks.example.com:443/a").as_deref(),
            Some("https://hooks.example.com")
        );
        assert_eq!(
            audit_origin("http://hooks.example.com:8080/a?b=c").as_deref(),
            Some("http://hooks.example.com:8080")
        );
        assert_eq!(
            audit_origin("https://[2001:db8::1]:8443/x").as_deref(),
            Some("https://[2001:db8::1]:8443")
        );
        assert_eq!(audit_origin("not a url"), None);
        assert_eq!(audit_origin("https:///no-host"), None);
        assert_eq!(audit_origin("ftp://files.example.com/x"), None);
        assert_eq!(
            audit_origin("HTTPS://User:Pass@Hooks.Example.com:8443/T?token=X").as_deref(),
            Some("https://hooks.example.com:8443")
        );
        assert_eq!(
            audit_origin("http://[::1]/hook").as_deref(),
            Some("http://[::1]")
        );
    }
}

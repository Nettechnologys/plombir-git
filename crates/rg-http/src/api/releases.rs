//! Release REST API.
//!
//! GET    /api/v1/repos/:owner/:name/releases                      — list releases
//! POST   /api/v1/repos/:owner/:name/releases                      — create release
//! GET    /api/v1/repos/:owner/:name/releases/:id                 — get release
//! PATCH  /api/v1/repos/:owner/:name/releases/:id                 — update release
//! DELETE /api/v1/repos/:owner/:name/releases/:id                 — delete release
//! GET    /api/v1/repos/:owner/:name/releases/:release_id/assets   — list assets
//! POST   /api/v1/repos/:owner/:name/releases/:release_id/assets   — upload asset
//! GET    /api/v1/repos/:owner/:name/releases/assets/:asset_id     — get asset
//! GET    /api/v1/repos/:owner/:name/releases/assets/:asset_id/download — download asset
//! DELETE /api/v1/repos/:owner/:name/releases/assets/:asset_id     — delete asset

use axum::body::Body;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use futures::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;

use crate::api::repo_access::{RepoRead, RepoWrite};
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::stored_file::{self, Asked, Packing, StoredFile};
use crate::AppState;

/// Maximum size of one release asset (512 MiB), enforced both by the route's
/// transport wrapper and by the streaming spool as a defense in depth.
pub(crate) const RELEASE_ASSET_UPLOAD_MAX_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug)]
struct StagedReleaseUpload {
    path: tempfile::TempPath,
    len: u64,
}

/// Stream one release asset into a request-private file with bounded memory.
async fn stage_release_upload(
    body: Body,
    repo_root: &std::path::Path,
    max_bytes: usize,
) -> Result<StagedReleaseUpload, AppError> {
    let staging_dir = rg_core::staging::StagingArea::ReleaseUploads.path_in(repo_root);
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(|error| {
            AppError::internal(rg_core::platform::fs::describe_path_error(
                "release asset staging directory",
                &staging_dir,
                &error,
                rg_core::platform::fs::BLOB_STORAGE_HINT,
            ))
        })?;
    let staged = tempfile::Builder::new()
        .prefix("release-")
        .suffix(".upload")
        .tempfile_in(&staging_dir)
        .map_err(|error| {
            AppError::internal(rg_core::platform::fs::describe_path_error(
                "release asset staging file",
                &staging_dir,
                &error,
                rg_core::platform::fs::BLOB_STORAGE_HINT,
            ))
        })?;
    let (file, path) = staged.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut stream = body.into_data_stream();
    let mut len = 0_usize;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let inner = error.into_inner();
                if crate::body_limit::is_length_limit_error(&*inner) {
                    return Err(AppError::payload_too_large(format!(
                        "release asset exceeds the configured {max_bytes}-byte request limit"
                    )));
                }
                if crate::body_limit::is_idle_error(&*inner) {
                    return Err(AppError::TooSlow(format!(
                        "the release asset was cut off: {inner}"
                    )));
                }
                return Err(AppError::bad_request(format!(
                    "failed to read release asset body: {inner}"
                )));
            }
        };
        len = len
            .checked_add(chunk.len())
            .filter(|size| *size <= max_bytes)
            .ok_or_else(|| {
                AppError::payload_too_large(format!(
                    "release asset exceeds the configured {max_bytes}-byte request limit"
                ))
            })?;
        file.write_all(&chunk).await.map_err(|error| {
            AppError::internal(rg_core::platform::fs::describe_path_error(
                "release asset staging file",
                &path,
                &error,
                rg_core::platform::fs::BLOB_STORAGE_HINT,
            ))
        })?;
    }
    file.flush().await.map_err(|error| {
        AppError::internal(rg_core::platform::fs::describe_path_error(
            "release asset staging file",
            &path,
            &error,
            rg_core::platform::fs::BLOB_STORAGE_HINT,
        ))
    })?;
    drop(file);

    Ok(StagedReleaseUpload {
        path,
        len: len as u64,
    })
}

// Release visibility depends on the caller and can change on publication or
// withdrawal. Never let a shared cache replay a writer's draft response.
async fn private_release_response(
    response: impl std::future::Future<Output = axum::response::Response>,
) -> axum::response::Response {
    let mut response = response.await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

// ── Access gates ──────────────────────────────────────────────────────
//
// These routes carry the repository in the path but address the release (or
// asset) by a *global* id, so the permission check and the object it guards are
// two different things. Checking only the repository proves the caller can open
// (or write to) some repo — it says nothing about where the id points, and a
// public repo of their own is enough to reach a private repo's releases. Every
// helper below therefore re-anchors the object to the repository that was
// checked, and hands the resolved model back so handlers act on the id that was
// verified rather than the one from the path.
//
// A mismatch answers 404, not 403: a 403 would still confirm that the id
// exists, which is most of what an id-walking caller wants to learn.

/// Anchor a release to an already-authorized repository.
async fn release_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    release_id: i64,
    viewer: Option<i64>,
) -> Result<rg_db::entities::release::Model, AppError> {
    let release = rg_core::release::service::get_release(&state.db, release_id).await?;
    if release.repo_id != repo.id
        || (release.is_draft && !super::repo_access::may_write(state, repo, viewer).await?)
    {
        return Err(AppError::not_found("release not found"));
    }

    Ok(release)
}

/// Anchor an asset to an already-authorized repository, through its release.
async fn asset_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    asset_id: i64,
    viewer: Option<i64>,
) -> Result<rg_db::entities::release_asset::Model, AppError> {
    asset_and_release_in_repo(state, repo, asset_id, viewer)
        .await
        .map(|(asset, _)| asset)
}

/// [`asset_in_repo`], keeping the release it was anchored through — the
/// journal names an asset by its release's tag.
async fn asset_and_release_in_repo(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
    asset_id: i64,
    viewer: Option<i64>,
) -> Result<
    (
        rg_db::entities::release_asset::Model,
        rg_db::entities::release::Model,
    ),
    AppError,
> {
    let asset = rg_core::release::service::get_asset(&state.db, asset_id).await?;
    let release = rg_core::release::service::get_release(&state.db, asset.release_id).await?;
    if release.repo_id != repo.id
        || (release.is_draft && !super::repo_access::may_write(state, repo, viewer).await?)
    {
        return Err(AppError::from(rg_core::error::not_found("asset")));
    }

    Ok((asset, release))
}

/// One journal row for a release mutation that changes what a download gets.
///
/// Creating a release and uploading an asset are attributed by their rows
/// (`author_id`, `uploader_id` with the asset's `sha256`). Everything else that
/// changes what somebody downloads under a tag — an asset or release removed,
/// a draft published or pulled back, the prerelease mark moved (both decide
/// what `releases/latest` answers), an attestation signed — used to leave no
/// trace: whoever deleted `app-1.0.tar.gz` before somebody uploaded a new one
/// under that name was nowhere on record (card_215e51dcb498). The package
/// registries journal the same class of change; see `supply_chain_journal_census`.
///
/// Written after the change and never turned into an error, like the registry
/// rows: the mutation is done. A deletion is not written here but with its row,
/// from the same [`release_event`].
#[allow(clippy::too_many_arguments)]
async fn record_release_event(
    state: &AppState,
    actor_id: i64,
    headers: &HeaderMap,
    action: &str,
    (owner, name): (&str, &str),
    release: &rg_db::entities::release::Model,
    asset: Option<&rg_db::entities::release_asset::Model>,
    extra: serde_json::Value,
) {
    let actor = rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, actor_id).await;
    let event = release_event(
        &actor,
        headers,
        action,
        (owner, name),
        release,
        asset,
        extra,
    );
    rg_core::audit::record_event(&state.db, &event).await;
}

/// What the journal says about `action` on `release`, or on its `asset`.
fn release_event(
    actor: &rg_core::audit::AuditActor,
    headers: &HeaderMap,
    action: &str,
    (owner, name): (&str, &str),
    release: &rg_db::entities::release::Model,
    asset: Option<&rg_db::entities::release_asset::Model>,
    extra: serde_json::Value,
) -> rg_core::audit::AuditEvent {
    let mut details = serde_json::json!({
        "repo": format!("{owner}/{name}"),
        "tag": release.tag_name,
    });
    let (resource_type, resource_id, resource_name) = match asset {
        Some(asset) => {
            details["filename"] = serde_json::Value::from(asset.filename.as_str());
            details["sha256"] = serde_json::Value::from(asset.sha256.as_deref());
            (
                "release_asset",
                asset.id,
                format!("{owner}/{name}@{}/{}", release.tag_name, asset.filename),
            )
        }
        None => (
            "release",
            release.id,
            format!("{owner}/{name}@{}", release.tag_name),
        ),
    };
    if let (Some(details), serde_json::Value::Object(extra)) = (details.as_object_mut(), extra) {
        details.extend(extra);
    }
    rg_core::audit::AuditEvent::new(
        actor,
        action,
        Some(resource_type),
        Some(resource_id),
        Some(&resource_name),
        Some(headers),
        Some(details),
    )
}

/// Request body for creating a release.
#[derive(Deserialize, ToSchema)]
pub struct CreateReleaseRequest {
    pub tag_name: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commitish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_prerelease: Option<bool>,
}

/// Request body for updating a release.
#[derive(Deserialize, ToSchema)]
pub struct UpdateReleaseRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_prerelease: Option<bool>,
}

/// GET /api/v1/repos/:owner/:name/releases
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_releases(
    State(state): State<AppState>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Query(params): Query<PaginationParams>,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        let pagination = params.clamp();
        let offset = pagination.offset();
        let limit = pagination.limit();

        let include_drafts = match super::repo_access::may_write(&state, &repo, viewer).await {
            Ok(allowed) => allowed,
            Err(error) => return error.into_response(),
        };
        match rg_core::release::service::list_releases(
            &state.db,
            repo.id,
            include_drafts,
            offset,
            limit,
        )
        .await
        {
            Ok((releases, total)) => {
                let links = crate::html_url::Links::new(&state, &owner, &name);
                let releases: Vec<serde_json::Value> = releases
                    .into_iter()
                    .map(|release| {
                        let html_url = links.release(release.id);
                        crate::html_url::with_html_url(release, html_url)
                    })
                    .collect();
                (
                    StatusCode::OK,
                    Json(PaginatedResponse::new(releases, &pagination, total as u64)),
                )
                    .into_response()
            }
            Err(e) => AppError::from(e).into_response(),
        }
    })
    .await
}

/// POST /api/v1/repos/:owner/:name/releases
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/releases",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "A release with that tag already exists", body = serde_json::Value),
    ),
)]
pub async fn create_release(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    RepoWrite {
        repo,
        actor_id: user_id,
    }: RepoWrite,
    Json(body): Json<CreateReleaseRequest>,
) -> impl IntoResponse {
    // The release is created *in* the resolved repository, so this route carries
    // no foreign id — the shared gate is enough, and it keeps one copy of the
    // resolve-then-check sequence instead of a second hand-rolled one.

    // H-02: Validate owner/name before constructing repository path
    if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
        return AppError::bad_request(e.to_string()).into_response();
    }
    if let Err(e) = rg_core::platform::validate_repo_path(&name) {
        return AppError::bad_request(e.to_string()).into_response();
    }

    let repo_path = state.repo_root.join(format!("{}/{}.git", owner, name));

    // The repository's own default branch, not a spelling of one: a
    // repository on `master` has no `main` to tag (card_4d406b01b722).
    let target = body
        .target_commitish
        .clone()
        .filter(|target| !target.is_empty())
        .unwrap_or_else(|| repo.default_branch.clone());
    let (link_owner, link_name) = (owner.clone(), name.clone());
    let owned_state = state.clone();
    let release_ci_state = state.clone();
    let repo_id = repo.id;
    match state
        .tracked_ref_operation(async move {
            let changes = rg_core::release::service::publish_release(
                &rg_core::db::Db::new(owned_state.db.clone(), owned_state.db_write.clone()),
                &repo_path,
                repo_id,
                user_id,
                &body.tag_name,
                &body.title,
                body.body.as_deref(),
                &target,
                body.is_draft.unwrap_or(false),
                body.is_prerelease.unwrap_or(false),
                move |tag| {
                    owned_state.spawn_post_push_hooks(
                        repo_id,
                        Some(user_id),
                        rg_core::push_hooks::PushOrigin::of_current_credential(),
                        vec![tag],
                    );
                },
            )
            .await?;
            if changes.published {
                let action = if changes.release.is_prerelease {
                    rg_core::ci::RELEASE_ACTION_DIRECT_PRERELEASE
                } else {
                    rg_core::ci::RELEASE_ACTION_DIRECT
                };
                release_ci_state.spawn_release_ci(
                    repo_id,
                    user_id,
                    changes.release.tag_name.clone(),
                    action,
                );
            }
            Ok(*changes.release)
        })
        .await
    {
        Ok(release) => {
            let html_url =
                crate::html_url::Links::new(&state, &link_owner, &link_name).release(release.id);
            (
                StatusCode::CREATED,
                Json(crate::html_url::with_html_url(release, html_url)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/releases/:id
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases/{id}",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_release(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        // The service marks a genuine miss with `rg_core::error::NotFound`, so this
        // still answers 404 for a deleted release — but a database outage surfaces
        // as 503 instead of telling the client the release is gone.
        match release_in_repo(&state, &repo, id, viewer).await {
            Ok(release) => {
                let html_url =
                    crate::html_url::Links::new(&state, &owner, &name).release(release.id);
                (
                    StatusCode::OK,
                    Json(crate::html_url::with_html_url(release, html_url)),
                )
                    .into_response()
            }
            Err(e) => e.into_response(),
        }
    })
    .await
}

/// PATCH /api/v1/repos/:owner/:name/releases/:id
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/releases/{id}",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn update_release(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    headers: HeaderMap,
    Json(body): Json<UpdateReleaseRequest>,
) -> impl IntoResponse {
    // Write access to `owner/name` says nothing about where `id` points: the
    // release has to live in the repository the permission was checked against.
    let release = match release_in_repo(&state, &repo, id, Some(actor_id)).await {
        Ok(release) => release,
        Err(e) => return e.into_response(),
    };

    // Validate path segments whenever publishing may occur (including if a
    // concurrent unpublish turns an already-published release into a draft
    // before the guarded update commits).
    if body.is_draft == Some(false) {
        for segment in [&owner, &name] {
            if let Err(e) = rg_core::platform::validate_repo_path(segment) {
                return AppError::bad_request(e.to_string()).into_response();
            }
        }
    }

    let (link_owner, link_name) = (owner.clone(), name.clone());
    let owned_state = state.clone();
    match state
        .tracked_ref_operation(async move {
            const MAX_PUBLISH_RETRIES: usize = 4;
            let db_pools =
                rg_core::db::Db::new(owned_state.db.clone(), owned_state.db_write.clone());
            let mut current = release;
            let mut tag_checked = false;
            let mut attempts = 0usize;
            let changes = loop {
                let will_publish = current.is_draft && body.is_draft == Some(false);
                if will_publish && !tag_checked {
                    let repo_path = owned_state.repo_root.join(format!("{owner}/{name}.git"));
                    if let Some(tag) = rg_core::release::service::ensure_release_tag(
                        &owned_state.db,
                        &repo_path,
                        repo.id,
                        actor_id,
                        &current.tag_name,
                        &current.target_commitish,
                    )
                    .await?
                    {
                        owned_state.spawn_post_push_hooks(
                            repo.id,
                            Some(actor_id),
                            rg_core::push_hooks::PushOrigin::of_current_credential(),
                            vec![tag],
                        );
                    }
                    tag_checked = true;
                }
                match rg_core::release::service::update_release_guarded(
                    &db_pools,
                    repo.id,
                    current.id,
                    body.title.as_deref(),
                    body.body.as_deref(),
                    body.is_draft,
                    body.is_prerelease,
                    actor_id,
                    tag_checked,
                )
                .await?
                {
                    rg_core::release::service::ReleaseUpdate::Updated(changes) => {
                        break changes;
                    }
                    rg_core::release::service::ReleaseUpdate::NeedsPublishCheck => {
                        attempts += 1;
                        if attempts >= MAX_PUBLISH_RETRIES {
                            return Err(rg_core::error::conflict(
                                "release draft state changed concurrently; retry the request",
                            ));
                        }
                        // A concurrent unpublish moved the release to draft
                        // after our initial read. Re-read and pass through
                        // `ensure_release_tag` before allowing publication.
                        current =
                            rg_core::release::service::get_release(&owned_state.db, current.id)
                                .await?;
                        if current.repo_id != repo.id {
                            return Err(rg_core::error::not_found("release"));
                        }
                    }
                }
            };
            if changes.published {
                let action = if changes.release.is_prerelease {
                    rg_core::ci::RELEASE_ACTION_FROM_DRAFT_PRERELEASE
                } else {
                    rg_core::ci::RELEASE_ACTION_FROM_DRAFT
                };
                owned_state.spawn_release_ci(
                    repo.id,
                    actor_id,
                    changes.release.tag_name.clone(),
                    action,
                );
            }
            Ok(changes)
        })
        .await
    {
        Ok(changes) => {
            let release = *changes.release;
            let coordinates = (link_owner.as_str(), link_name.as_str());
            if let Some(is_draft) = changes.draft_changed {
                record_release_event(
                    &state,
                    actor_id,
                    &headers,
                    if is_draft {
                        "release.unpublish"
                    } else {
                        "release.publish"
                    },
                    coordinates,
                    &release,
                    None,
                    serde_json::json!({}),
                )
                .await;
            }
            if let Some(is_prerelease) = changes.prerelease_changed {
                record_release_event(
                    &state,
                    actor_id,
                    &headers,
                    "release.prerelease.set",
                    coordinates,
                    &release,
                    None,
                    serde_json::json!({ "prerelease": is_prerelease }),
                )
                .await;
            }
            let html_url =
                crate::html_url::Links::new(&state, &link_owner, &link_name).release(release.id);
            (
                StatusCode::OK,
                Json(crate::html_url::with_html_url(release, html_url)),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/repos/:owner/:name/releases/:id
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/releases/{id}",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "An earlier deletion of it is not finished, another one is \
                                     under way, or the repository is being moved, deleted or \
                                     imported into: try again in a minute",
         body = serde_json::Value),
    ),
)]
pub async fn delete_release(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    headers: HeaderMap,
) -> impl IntoResponse {
    let release = match release_in_repo(&state, &repo, id, Some(actor_id)).await {
        Ok(release) => release,
        Err(e) => return e.into_response(),
    };
    let actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let audit = release_event(
        &actor,
        &headers,
        "release.delete",
        (&owner, &name),
        &release,
        None,
        serde_json::json!({}),
    );

    match rg_core::release::service::delete_release(
        &rg_core::db::Db::new(state.db.clone(), state.db_write.clone()),
        release.id,
        state.blob_storage.as_ref(),
        &state.repo_root,
        &audit,
    )
    .await
    {
        Ok(()) => (
            StatusCode::NO_CONTENT,
            Json(serde_json::json!({ "deleted": true })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ─── Release Assets ────────────────────────────────────────────────────────

/// GET /api/v1/repos/:owner/:name/releases/:release_id/assets
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases/{release_id}/assets",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("release_id" = i64, Path, description = "release_id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_assets(
    State(state): State<AppState>,
    Path((_, _, release_id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        if let Err(e) = release_in_repo(&state, &repo, release_id, viewer).await {
            return e.into_response();
        }

        match rg_core::release::service::list_assets(&state.db, release_id).await {
            Ok(assets) => (StatusCode::OK, Json(serde_json::json!(assets))).into_response(),
            Err(e) => AppError::from(e).into_response(),
        }
    })
    .await
}

/// POST /api/v1/repos/:owner/:name/releases/:release_id/assets
///
/// Upload a release asset. The request body is the raw file content.
/// Required headers:
///   - `Content-Disposition`: `attachment; filename*=UTF-8''...`
///   - `Content-Type`: MIME type of the file (used as asset content_type)
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/releases/{release_id}/assets",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("release_id" = i64, Path, description = "release_id"),
    ),
    request_body(content_type = "application/octet-stream"),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "The repository is being moved, deleted or imported into", body = serde_json::Value),
        (status = 408, description = "The asset arrives too slowly", body = serde_json::Value),
        (status = 413, description = "Release asset exceeds the configured limit", body = serde_json::Value),
        (status = 500, description = "Server error", body = serde_json::Value),
        (status = 503, description = "As many packages and assets are being uploaded as may be at a time; try again later", body = serde_json::Value),
    ),
)]
pub async fn upload_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((_, _, release_id)): Path<(String, String, i64)>,
    RepoWrite {
        repo,
        actor_id: user_id,
    }: RepoWrite,
    body: Body,
) -> impl IntoResponse {
    // Gate before reading the body: the release must belong to the repository
    // whose write permission was just checked, otherwise the asset lands in
    // someone else's release.
    let release = match release_in_repo(&state, &repo, release_id, Some(user_id)).await {
        Ok(release) => release,
        Err(e) => return e.into_response(),
    };

    let filename = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::content_disposition::filename_from_disposition)
        .or_else(|| {
            headers
                .get("x-asset-filename")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        });

    let filename = match filename {
        Some(f) if !f.is_empty() => f,
        _ => {
            return AppError::bad_request("missing required asset filename").into_response();
        }
    };

    // The name is a path twice over once stored — the blob key, and the
    // pre-migration layout under `repo_root` — and `filename*` is
    // percent-decoded, so `%2F` and `..` used to reach the row as `/` and
    // `..` (security audit finding #1). The service refuses the same name
    // again before it inserts anything; checking here first keeps a body of
    // up to the asset limit from being staged for a request that cannot
    // succeed. Typed `InvalidRequest`, so `AppError::from` answers `400`.
    if let Err(error) =
        rg_core::platform::path::validate_upload_filename("release asset", &filename)
    {
        return AppError::from(error).into_response();
    }

    // Stored already normalised (security audit finding #8): the row never
    // carries a type a browser would run, so a reader that forgets
    // `served_upload_type` — or any other consumer of the column — cannot
    // turn a `.js` asset back into a script of this origin.
    let content_type = crate::content_disposition::passive_upload_type(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream"),
    )
    .to_string();

    // With `[limits].release_assets_max_per_release` set, a full release is
    // refused before the body is spooled: the per-file ceiling bounds one
    // request, not how many a release answers.
    if let Some(max_assets) = state.storage_limits.release_assets_max_per_release {
        match rg_db::ops::release_ops::count_assets(&state.db, release.id).await {
            Ok(count) if count >= max_assets => {
                return AppError::payload_too_large(format!(
                    "the release already holds the maximum of {max_assets} asset(s) \
                     ([limits].release_assets_max_per_release)"
                ))
                .into_response();
            }
            Ok(_) => {}
            Err(error) => return AppError::from(error).into_response(),
        }
    }

    let room = &state.upload_rooms.packages;
    let source = rg_core::git_sessions::SessionSource::Account(user_id);
    let (body, _place) = match room.receive(&state, Some(source), &headers, body).await {
        Ok(received) => received,
        Err(refused) => return refused.told("packages and release files").into_response(),
    };
    let staged =
        match stage_release_upload(body, &state.repo_root, RELEASE_ASSET_UPLOAD_MAX_BYTES).await {
            Ok(staged) => staged,
            Err(error) => return error.into_response(),
        };

    // The repository's shared budget; the spool is dropped with `staged`.
    if let Err(error) =
        rg_core::storage_quota::check_room(&state.db, repo.id, staged.len, &state.storage_limits)
            .await
    {
        return AppError::from(error.into_service_error()).into_response();
    }

    match rg_core::release::service::upload_asset_from_file(
        &state.db,
        release.id,
        state.blob_storage.as_ref(),
        &state.repo_root,
        &filename,
        &content_type,
        user_id,
        &staged.path,
        staged.len,
    )
    .await
    {
        Ok(asset) => (StatusCode::CREATED, Json(serde_json::json!(asset))).into_response(),
        // Everything the service can fail on lands here: a missing release, a
        // dropped database connection, and the blob-store write under
        // `repo_root`. Only the first is about the request, so classify on the
        // typed error instead of blaming the uploader for all three — a `400`
        // is the one answer a client will never retry.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/releases/assets/:asset_id
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_asset(
    State(state): State<AppState>,
    Path((_, _, asset_id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        match asset_in_repo(&state, &repo, asset_id, viewer).await {
            Ok(asset) => (StatusCode::OK, Json(serde_json::json!(asset))).into_response(),
            Err(e) => e.into_response(),
        }
    })
    .await
}

/// GET /api/v1/repos/:owner/:name/releases/assets/:asset_id/download
///
/// Downloads the release asset file and increments the download count.
///
/// Answers with both `Content-Disposition` forms — `filename="…"` for a client
/// that never learned RFC 5987, and `filename*=UTF-8''…` carrying the name the
/// asset was actually uploaded under.
///
/// A part of the file can be asked for, so an interrupted download goes on where
/// it stopped; see [`crate::stored_file`].
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}/download",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 200, description = "The file", content_type = "application/octet-stream"),
        (status = 206, description = "The part of the file that `Range` asked for", content_type = "application/octet-stream"),
        (status = 416, description = "`Range` begins after the end of the file"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn download_asset(
    State(state): State<AppState>,
    Path((owner, name, asset_id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
    asked: Asked,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        // Read access to the repository is only half of it — the asset id is
        // global, so it also has to belong to this repository or the check guards
        // the wrong object.
        if let Err(e) = asset_in_repo(&state, &repo, asset_id, viewer).await {
            return e.into_response();
        }

        let (asset, source) = match rg_core::release::service::download_asset(
            &state.db,
            asset_id,
            state.blob_storage.as_ref(),
            &state.repo_root,
            &owner,
            &name,
        )
        .await
        {
            Ok(pair) => pair,
            // The read half of the same split: a missing asset row is a 404, but an
            // unreadable blob store is not — and reporting it as one both hides the
            // outage and (since a 404 body is not sanitized) hands the client the
            // storage path from the error text.
            Err(error) => return AppError::from(error).into_response(),
        };

        let idle_secs = state.http_idle_timeout_secs;
        let what = format!("release asset {asset_id}");
        let sent = match source {
            rg_core::release::service::AssetSource::LocalFile { path, .. } => {
                let file = StoredFile {
                    path,
                    sha256: asset.sha256,
                    packing: Packing::None,
                    what,
                };
                state.checked_files.send(file, &asked, idle_secs).await
            }
            rg_core::release::service::AssetSource::Buffered(bytes) => {
                stored_file::send_bytes(bytes, asset.sha256.as_deref(), &what, &asked, idle_secs)
            }
        };
        let mut response = match sent {
            Ok(response) => response,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return AppError::not_found("release asset not found").into_response();
            }
            Err(error) => {
                return AppError::internal(format!("failed to send release asset: {error}"))
                    .into_response();
            }
        };
        // Never the uploader's type verbatim: a `.js` asset uploaded as
        // `text/javascript` was a script of this origin (card_36b620ab3467). The
        // name is unconditional: the old `if let Ok(..)` around a plain
        // `filename="…"` dropped the header entirely for an asset whose name is
        // not ASCII, and the browser then saved the file under whatever the URL
        // suggested — a `200` that quietly did not do what the endpoint documents.
        crate::content_disposition::apply_download_headers(
            response.headers_mut(),
            crate::content_disposition::served_upload_type(&asset.content_type),
            Some(&asset.filename),
        );
        response
    })
    .await
}

// ─── Release Asset Attestations (opt-in) ───────────────────────────────────

/// Identifier of this instance as the provenance builder.
fn attestation_builder_id(state: &AppState) -> String {
    state
        .external_url
        .as_deref()
        .map(|u| u.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "urn:plombir-git:instance".to_string())
}

/// POST /api/v1/repos/:owner/:name/releases/assets/:asset_id/attestation
///
/// Sign a detached Ed25519 provenance attestation for the asset with the
/// instance key and store it. Requires write permission. Opt-in: returns 404
/// when attestation is disabled on the instance.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}/attestation",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 201, description = "Attestation created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "Not found / feature disabled", body = serde_json::Value),
    ),
)]
pub async fn sign_asset_attestation(
    State(state): State<AppState>,
    Path((owner, name, asset_id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !state.attestation_enabled {
        return AppError::not_found("attestation is not enabled").into_response();
    }

    let (asset, release) =
        match asset_and_release_in_repo(&state, &repo, asset_id, Some(actor_id)).await {
            Ok(anchored) => anchored,
            Err(e) => return e.into_response(),
        };

    let builder_id = attestation_builder_id(&state);
    // Read without the cache: a release signed seconds after a revocation must
    // not carry the revoked key.
    let keys = match state.instance_keys.fresh().await {
        Ok(keys) => keys,
        Err(e) => return AppError::from(e).into_response(),
    };
    match rg_core::release::service::sign_asset_attestation(
        &state.db,
        asset.id,
        keys.active(),
        &builder_id,
    )
    .await
    {
        Ok((asset, envelope)) => {
            record_release_event(
                &state,
                actor_id,
                &headers,
                "release.asset.attest",
                (&owner, &name),
                &release,
                Some(&asset),
                serde_json::json!({ "builder_id": builder_id }),
            )
            .await;
            (StatusCode::CREATED, Json(serde_json::json!(envelope))).into_response()
        }
        // A legacy asset with no recorded digest is the only client-fixable
        // failure here (typed `InvalidRequest`); a missing asset is a 404 and a
        // dropped connection a 503.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/repos/:owner/:name/releases/assets/:asset_id/attestation
///
/// Return the stored detached attestation envelope for the asset. Read
/// permission. Opt-in: 404 when disabled or when the asset has no attestation.
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}/attestation",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 200, description = "Attestation envelope", body = serde_json::Value),
        (status = 404, description = "Not found / feature disabled", body = serde_json::Value),
    ),
)]
pub async fn get_asset_attestation(
    State(state): State<AppState>,
    Path((_, _, asset_id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        if !state.attestation_enabled {
            return AppError::not_found("attestation is not enabled").into_response();
        }

        // Read access to the repository in the path is only half of it — the
        // envelope belongs to a globally addressed asset, and it carries the
        // filename and digest of a release that may live in a private repository
        // the caller cannot open.
        let asset = match asset_in_repo(&state, &repo, asset_id, viewer).await {
            Ok(asset) => asset,
            Err(e) => return e.into_response(),
        };

        match rg_core::release::service::get_asset_attestation(&state.db, asset.id).await {
            Ok(Some(envelope)) => {
                (StatusCode::OK, Json(serde_json::json!(envelope))).into_response()
            }
            Ok(None) => AppError::not_found("asset has no attestation").into_response(),
            Err(e) => AppError::from(e).into_response(),
        }
    })
    .await
}

/// POST /api/v1/repos/:owner/:name/releases/assets/:asset_id/attestation/verify
///
/// Verify the stored attestation against the instance key and the asset's
/// current bytes. Read permission. Returns `{ verified, reason, ... }`.
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}/attestation/verify",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 200, description = "Verification report", body = serde_json::Value),
        (status = 404, description = "Not found / feature disabled", body = serde_json::Value),
    ),
)]
pub async fn verify_asset_attestation(
    State(state): State<AppState>,
    Path((owner, name, asset_id)): Path<(String, String, i64)>,
    RepoRead { repo }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    private_release_response(async {
        let viewer = super::auth::extract_user_id(&headers, &state.jwt_secret);

        if !state.attestation_enabled {
            return AppError::not_found("attestation is not enabled").into_response();
        }

        let asset = match asset_in_repo(&state, &repo, asset_id, viewer).await {
            Ok(asset) => asset,
            Err(e) => return e.into_response(),
        };

        let keys = match state.instance_keys.current().await {
            Ok(keys) => keys,
            Err(e) => return AppError::from(e).into_response(),
        };
        match rg_core::release::service::verify_asset_attestation(
            &state.db,
            asset.id,
            state.blob_storage.as_ref(),
            &state.repo_root,
            &owner,
            &name,
            &keys,
        )
        .await
        {
            Ok(report) => (StatusCode::OK, Json(serde_json::json!(report))).into_response(),
            // Verification reads the asset's current bytes, so an unreadable blob
            // store used to be reported as "no such attestation" — with the storage
            // path in the (unsanitized) 404 body.
            Err(e) => AppError::from(e).into_response(),
        }
    })
    .await
}

/// DELETE /api/v1/repos/:owner/:name/releases/assets/:asset_id
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/releases/assets/{asset_id}",
    tag = "Releases",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("asset_id" = i64, Path, description = "asset_id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "An earlier deletion of it is not finished, another one is \
                                     under way, or the repository is being moved, deleted or \
                                     imported into: try again in a minute",
         body = serde_json::Value),
    ),
)]
pub async fn delete_asset(
    State(state): State<AppState>,
    Path((owner, name, asset_id)): Path<(String, String, i64)>,
    RepoWrite { repo, actor_id }: RepoWrite,
    headers: HeaderMap,
) -> impl IntoResponse {
    // `owner`/`name` below only build the storage path — on their own they never
    // constrain which asset row is deleted, so the id has to be anchored first.
    let (asset, release) =
        match asset_and_release_in_repo(&state, &repo, asset_id, Some(actor_id)).await {
            Ok(anchored) => anchored,
            Err(e) => return e.into_response(),
        };

    let actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let audit = release_event(
        &actor,
        &headers,
        "release.asset.delete",
        (&owner, &name),
        &release,
        Some(&asset),
        serde_json::json!({}),
    );

    match rg_core::release::service::delete_asset(
        &state.db,
        asset.id,
        state.blob_storage.as_ref(),
        &state.repo_root,
        &audit,
    )
    .await
    {
        Ok(()) => (
            StatusCode::NO_CONTENT,
            Json(serde_json::json!({ "deleted": true })),
        )
            .into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

#[cfg(test)]
mod release_upload_staging_tests {
    use super::*;
    use axum::body::Bytes;
    use std::convert::Infallible;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    #[test]
    fn production_upload_path_keeps_the_body_out_of_one_heap_buffer() {
        let source = include_str!("releases.rs");
        let production = rust_source::production_rust_code_with_doc_comments(source);
        let handler = production
            .split_once("pub async fn upload_asset(")
            .expect("release upload handler")
            .1
            .split_once("/// GET /api/v1/repos/:owner/:name/releases/assets/:asset_id")
            .expect("handler end marker")
            .0;

        assert!(handler.contains("stage_release_upload("));
        assert!(handler.contains("upload_asset_from_file("));
        assert!(
            !production.contains("to_bytes("),
            "release production code must not reintroduce full-body heap collection"
        );
    }

    #[tokio::test]
    async fn request_chunks_are_spooled_and_the_temporary_file_is_retired() {
        let root = tempfile::tempdir().unwrap();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"first-")),
            Ok::<_, Infallible>(Bytes::from_static(b"second")),
        ]));

        let staged = stage_release_upload(body, root.path(), 12).await.unwrap();
        let path = staged.path.to_path_buf();
        assert_eq!(staged.len, 12);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"first-second");
        drop(staged);
        assert!(!path.exists(), "TempPath must retire the release spool");
    }

    #[tokio::test]
    async fn chunked_transport_overflow_is_413_and_leaves_no_spool() {
        let root = tempfile::tempdir().unwrap();
        let chunks = futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"123")),
            Ok::<_, Infallible>(Bytes::from_static(b"45")),
        ]);
        let body = Body::from_stream(chunks);
        let limited = Body::new(http_body_util::Limited::new(body, 4));

        let error = stage_release_upload(limited, root.path(), 10)
            .await
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(error
            .to_string()
            .contains("configured 10-byte request limit"));
        assert_eq!(
            std::fs::read_dir(root.path().join(".tmp/release-uploads"))
                .unwrap()
                .count(),
            0,
            "a refused chunked upload left a spool behind"
        );
    }
}

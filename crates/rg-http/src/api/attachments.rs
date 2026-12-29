//! Issue, pull-request and comment attachment APIs.

use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::api::repo_access::{self, RepoAuthRead, RepoRead};
use crate::error::AppError;
use crate::stored_file::{self, Asked, Packing, StoredFile};
use crate::upload_room::UnreadForm;
use crate::AppState;
use rg_core::attachment::AttachmentTarget;
use rg_core::platform::fs::discard_file_async;
use rg_db::ops::comment_kind::CommentKind;
use std::collections::HashMap;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct UploadQuery {
    pub name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AttachmentResponse {
    pub id: i64,
    pub uuid: String,
    pub name: String,
    pub size: i64,
    pub content_type: String,
    pub download_count: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub browser_download_url: String,
    /// Hex-encoded SHA-256 of the bytes, recorded at upload. `None` for legacy
    /// attachments uploaded before digest tracking existed.
    pub sha256: Option<String>,
}

#[derive(Clone, Copy)]
enum TargetKind {
    Issue,
    PullRequest,
    IssueComment,
    ReviewComment,
}

struct ResolvedTarget {
    target: AttachmentTarget,
    author_id: i64,
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/issues/{number}/assets", tag = "Attachments", responses((status = 200, body = serde_json::Value)))]
pub async fn list_issue_attachments(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> Response {
    list(&state, repo_model, &owner, &repo, TargetKind::Issue, number).await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues/{number}/assets",
    tag = "Attachments",
    params(UploadQuery),
    request_body(content_type = "multipart/form-data"),
    responses(
        (status = 201, body = serde_json::Value),
        (status = 408, description = "The attachment arrives too slowly", body = serde_json::Value),
        (status = 413, description = "Attachment above the 100 MiB per-file ceiling, or the 101 MiB request-body ceiling that frames it", body = serde_json::Value),
        (status = 503, description = "As many attachments are being uploaded as may be at a time; try again later", body = serde_json::Value),
    )
)]
pub async fn create_issue_attachment(
    State(state): State<AppState>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Query(query): Query<UploadQuery>,
    form: UnreadForm,
) -> Response {
    create(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::Issue,
        number,
        query,
        form,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/issues/{number}/assets/{attachment_id}", tag = "Attachments", responses((status = 200, body = Vec<u8>), (status = 206, description = "The part of the file that `Range` asked for", body = Vec<u8>), (status = 416, description = "`Range` begins after the end of the file")))]
pub async fn get_issue_attachment(
    State(state): State<AppState>,
    Path((owner, repo, number, attachment_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    asked: Asked,
) -> Response {
    download(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::Issue,
        number,
        attachment_id,
        &asked,
    )
    .await
}

#[utoipa::path(delete, path = "/repos/{owner}/{name}/issues/{number}/assets/{attachment_id}", tag = "Attachments", responses((status = 204)))]
pub async fn delete_issue_attachment(
    State(state): State<AppState>,
    Path((owner, repo, number, attachment_id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
) -> Response {
    delete(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::Issue,
        number,
        attachment_id,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/pulls/{number}/assets", tag = "Attachments", responses((status = 200, body = serde_json::Value)))]
pub async fn list_pull_request_attachments(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> Response {
    list(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::PullRequest,
        number,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/assets",
    tag = "Attachments",
    params(UploadQuery),
    request_body(content_type = "multipart/form-data"),
    responses(
        (status = 201, body = serde_json::Value),
        (status = 408, description = "The attachment arrives too slowly", body = serde_json::Value),
        (status = 413, description = "Attachment above the 100 MiB per-file ceiling, or the 101 MiB request-body ceiling that frames it", body = serde_json::Value),
        (status = 503, description = "As many attachments are being uploaded as may be at a time; try again later", body = serde_json::Value),
    )
)]
pub async fn create_pull_request_attachment(
    State(state): State<AppState>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Query(query): Query<UploadQuery>,
    form: UnreadForm,
) -> Response {
    create(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::PullRequest,
        number,
        query,
        form,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/pulls/{number}/assets/{attachment_id}", tag = "Attachments", responses((status = 200, body = Vec<u8>), (status = 206, description = "The part of the file that `Range` asked for", body = Vec<u8>), (status = 416, description = "`Range` begins after the end of the file")))]
pub async fn get_pull_request_attachment(
    State(state): State<AppState>,
    Path((owner, repo, number, attachment_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    asked: Asked,
) -> Response {
    download(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::PullRequest,
        number,
        attachment_id,
        &asked,
    )
    .await
}

#[utoipa::path(delete, path = "/repos/{owner}/{name}/pulls/{number}/assets/{attachment_id}", tag = "Attachments", responses((status = 204)))]
pub async fn delete_pull_request_attachment(
    State(state): State<AppState>,
    Path((owner, repo, number, attachment_id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
) -> Response {
    delete(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::PullRequest,
        number,
        attachment_id,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/issues/comments/{comment_id}/assets", tag = "Attachments", responses((status = 200, body = serde_json::Value)))]
pub async fn list_issue_comment_attachments(
    State(state): State<AppState>,
    Path((owner, repo, comment_id)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> Response {
    list(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::IssueComment,
        comment_id,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/issues/comments/{comment_id}/assets",
    tag = "Attachments",
    params(UploadQuery),
    request_body(content_type = "multipart/form-data"),
    responses(
        (status = 201, body = serde_json::Value),
        (status = 408, description = "The attachment arrives too slowly", body = serde_json::Value),
        (status = 413, description = "Attachment above the 100 MiB per-file ceiling, or the 101 MiB request-body ceiling that frames it", body = serde_json::Value),
        (status = 503, description = "As many attachments are being uploaded as may be at a time; try again later", body = serde_json::Value),
    )
)]
pub async fn create_issue_comment_attachment(
    State(state): State<AppState>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    Path((owner, repo, comment_id)): Path<(String, String, i64)>,
    Query(query): Query<UploadQuery>,
    form: UnreadForm,
) -> Response {
    create(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::IssueComment,
        comment_id,
        query,
        form,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/issues/comments/{comment_id}/assets/{attachment_id}", tag = "Attachments", responses((status = 200, body = Vec<u8>), (status = 206, description = "The part of the file that `Range` asked for", body = Vec<u8>), (status = 416, description = "`Range` begins after the end of the file")))]
pub async fn get_issue_comment_attachment(
    State(state): State<AppState>,
    Path((owner, repo, comment_id, attachment_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    asked: Asked,
) -> Response {
    download(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::IssueComment,
        comment_id,
        attachment_id,
        &asked,
    )
    .await
}

#[utoipa::path(delete, path = "/repos/{owner}/{name}/issues/comments/{comment_id}/assets/{attachment_id}", tag = "Attachments", responses((status = 204)))]
pub async fn delete_issue_comment_attachment(
    State(state): State<AppState>,
    Path((owner, repo, comment_id, attachment_id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
) -> Response {
    delete(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::IssueComment,
        comment_id,
        attachment_id,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets", tag = "Attachments", responses((status = 200, body = serde_json::Value)))]
pub async fn list_review_comment_attachments(
    State(state): State<AppState>,
    Path((owner, repo, comment_id)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> Response {
    list(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::ReviewComment,
        comment_id,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets",
    tag = "Attachments",
    params(UploadQuery),
    request_body(content_type = "multipart/form-data"),
    responses(
        (status = 201, body = serde_json::Value),
        (status = 408, description = "The attachment arrives too slowly", body = serde_json::Value),
        (status = 413, description = "Attachment above the 100 MiB per-file ceiling, or the 101 MiB request-body ceiling that frames it", body = serde_json::Value),
        (status = 503, description = "As many attachments are being uploaded as may be at a time; try again later", body = serde_json::Value),
    )
)]
pub async fn create_review_comment_attachment(
    State(state): State<AppState>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    Path((owner, repo, comment_id)): Path<(String, String, i64)>,
    Query(query): Query<UploadQuery>,
    form: UnreadForm,
) -> Response {
    create(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::ReviewComment,
        comment_id,
        query,
        form,
    )
    .await
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}", tag = "Attachments", responses((status = 200, body = Vec<u8>), (status = 206, description = "The part of the file that `Range` asked for", body = Vec<u8>), (status = 416, description = "`Range` begins after the end of the file")))]
pub async fn get_review_comment_attachment(
    State(state): State<AppState>,
    Path((owner, repo, comment_id, attachment_id)): Path<(String, String, i64, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    asked: Asked,
) -> Response {
    download(
        &state,
        repo_model,
        &owner,
        &repo,
        TargetKind::ReviewComment,
        comment_id,
        attachment_id,
        &asked,
    )
    .await
}

#[utoipa::path(delete, path = "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}", tag = "Attachments", responses((status = 204)))]
pub async fn delete_review_comment_attachment(
    State(state): State<AppState>,
    Path((owner, repo, comment_id, attachment_id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
) -> Response {
    delete(
        &state,
        repo_model,
        actor_id,
        &owner,
        &repo,
        TargetKind::ReviewComment,
        comment_id,
        attachment_id,
    )
    .await
}

async fn list(
    state: &AppState,
    repo_model: rg_db::entities::repository::Model,
    owner: &str,
    repo_name: &str,
    kind: TargetKind,
    target_id: i64,
) -> Response {
    let (repo, target) = match resolve(state, repo_model, kind, target_id).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    match rg_core::attachment::list_attachments(&state.db, repo.id, target.target).await {
        Ok(attachments) => Json(
            attachments
                .into_iter()
                .map(|attachment| response(owner, repo_name, kind, target_id, attachment))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// The attachments of the comments `comment_ids`, by comment, as the list of
/// each of them answers. The answers that carry comments carry these with them,
/// so a page of comments does not ask for the files of every one.
pub(crate) async fn of_comments(
    db: &rg_db::DatabaseConnection,
    owner: &str,
    repo_name: &str,
    repo_id: i64,
    kind: CommentKind,
    comment_ids: &[i64],
) -> Result<HashMap<i64, Vec<AttachmentResponse>>, AppError> {
    let target = match kind {
        CommentKind::Issue => TargetKind::IssueComment,
        CommentKind::Review => TargetKind::ReviewComment,
    };
    let found = rg_core::attachment::attachments_of_comments(db, repo_id, kind, comment_ids)
        .await
        .map_err(AppError::from)?;
    Ok(found
        .into_iter()
        .map(|(comment, attachments)| {
            let attachments = attachments
                .into_iter()
                .map(|attachment| response(owner, repo_name, target, comment, attachment))
                .collect();
            (comment, attachments)
        })
        .collect())
}

/// Where an in-flight attachment is staged and what has to be true about it.
const ATTACHMENT_STAGING_HINT: &str =
    "attachment uploads are staged in `.tmp/attachments/` under the `[server].repo_root` \
     directory; that directory must be writable by the user running plombir-git";

/// One actionable error for a filesystem failure while staging an upload.
///
/// The staging path is `repo_root/.tmp/attachments/<uuid>.upload` — built inside
/// the handler from a freshly generated UUID, so it appears in neither the
/// request nor the response. A bare `io::Error` leaves the operator with an
/// errno and no directory to act on, which is precisely what a repo root
/// bind-mounted from a host uid other than the container's produces.
fn upload_path_error(what: &str, path: &std::path::Path, error: &std::io::Error) -> AppError {
    AppError::internal(rg_core::platform::fs::describe_path_error(
        what,
        path,
        error,
        ATTACHMENT_STAGING_HINT,
    ))
}

fn attachment_body_error(error: MultipartError) -> AppError {
    if crate::body_limit::is_length_limit_error(&error) {
        AppError::payload_too_large("attachment exceeds the configured request-body limit")
    } else if crate::body_limit::is_idle_error(&error) {
        AppError::TooSlow(format!("the attachment was cut off: {error}"))
    } else {
        AppError::bad_request(error)
    }
}

/// Consume one attachment field into its request-private spool. Any failed
/// read retires the partial file before the typed body error reaches the HTTP
/// boundary.
async fn stage_attachment_field(
    mut field: Field<'_>,
    upload_path: &std::path::Path,
) -> Result<u64, AppError> {
    let mut upload = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(upload_path)
        .await
        .map_err(|error| upload_path_error("attachment staging file", upload_path, &error))?;

    let result = async {
        let mut size = 0_u64;
        loop {
            let chunk = match field.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => return Err(attachment_body_error(error)),
            };
            size = match size.checked_add(chunk.len() as u64) {
                Some(size) if size <= rg_core::attachment::MAX_ATTACHMENT_SIZE as u64 => size,
                _ => {
                    return Err(AppError::payload_too_large(
                        "attachment exceeds the 100 MiB file limit",
                    ));
                }
            };
            upload.write_all(&chunk).await.map_err(|error| {
                upload_path_error("attachment staging file", upload_path, &error)
            })?;
        }
        upload
            .flush()
            .await
            .map_err(|error| upload_path_error("attachment staging file", upload_path, &error))?;
        Ok(size)
    }
    .await;

    drop(upload);
    if result.is_err() {
        discard_file_async("attachment staging file", upload_path).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
/// `user_id` arrives from the handler's [`RepoAuthRead`] argument, so the
/// session is required *before* this function makes a `Multipart` of the request.
/// Deciding it here would have put the parser in front of the gate: an
/// anonymous caller on a public repository got a `415` from the body reader
/// instead of the `401` the route table declares.
async fn create(
    state: &AppState,
    repo_model: rg_db::entities::repository::Model,
    user_id: i64,
    owner: &str,
    repo_name: &str,
    kind: TargetKind,
    target_id: i64,
    query: UploadQuery,
    form: UnreadForm,
) -> Response {
    let (repo, target) = match resolve(state, repo_model, kind, target_id).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    // A check that could not run is not a check that said "no": while the
    // database was down `unwrap_or(false)` answered 403 to the repository's own
    // writers, so the failure read as the caller's fault.
    let can_write = match repo_access::may_write(state, &repo, Some(user_id)).await {
        Ok(allowed) => allowed,
        Err(error) => return error.into_response(),
    };
    if user_id != target.author_id && !can_write {
        return AppError::forbidden("write access denied").into_response();
    }

    let room = &state.upload_rooms.attachments;
    let received = room.receive_form(state, user_id, "attachments", form).await;
    let (mut multipart, _place) = match received {
        Ok(received) => received,
        Err(response) => return response,
    };
    let field = loop {
        match multipart.next_field().await {
            Ok(Some(field)) if field.name() == Some("attachment") => break field,
            Ok(Some(_)) => continue,
            Ok(None) => return AppError::bad_request("missing attachment field").into_response(),
            Err(error) => return attachment_body_error(error).into_response(),
        }
    };
    let filename = query
        .name
        .or_else(|| field.file_name().map(str::to_string))
        .unwrap_or_default();
    let content_type = field
        .content_type()
        .map(str::to_string)
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let upload_dir = rg_core::staging::StagingArea::Attachments.path_in(&state.repo_root);
    if let Err(error) = tokio::fs::create_dir_all(&upload_dir).await {
        return upload_path_error("attachment staging directory", &upload_dir, &error)
            .into_response();
    }
    let upload_path = upload_dir.join(format!("{}.upload", uuid::Uuid::new_v4()));
    let size = match stage_attachment_field(field, &upload_path).await {
        Ok(size) => size,
        Err(error) => return error.into_response(),
    };

    let result = rg_core::attachment::create_attachment_from_file(
        &state.db,
        state.blob_storage.as_ref(),
        repo.id,
        user_id,
        target.target,
        &filename,
        &content_type,
        &upload_path,
        size,
        &state.storage_limits,
    )
    .await;
    discard_file_async("attachment staging file", &upload_path).await;
    match result {
        Ok(attachment) => (
            StatusCode::CREATED,
            Json(response(owner, repo_name, kind, target_id, attachment)),
        )
            .into_response(),
        // Publishing the staged file is where the blob store, the quota query
        // and the filename rules all fail, and only the last of those is the
        // uploader's fault. `AppError::from` classifies on the typed
        // `InvalidRequest` / `NotFound` the service attaches, so an unwritable
        // `repo_root` is a retryable 500 instead of a 400 nobody retries — the
        // staging half of this handler already made that distinction.
        Err(error) => AppError::from(error).into_response(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn download(
    state: &AppState,
    repo_model: rg_db::entities::repository::Model,
    _owner: &str,
    _repo_name: &str,
    kind: TargetKind,
    target_id: i64,
    attachment_id: i64,
    asked: &Asked,
) -> Response {
    let (repo, target) = match resolve(state, repo_model, kind, target_id).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    match rg_core::attachment::get_attachment(&state.db, repo.id, target.target, attachment_id)
        .await
    {
        Ok(attachment) => match stream_attachment(state, &attachment, asked).await {
            Ok(response) => response,
            Err(error) => AppError::from(error).into_response(),
        },
        // `get_attachment` carries `rg_core::error::NotFound` for a row that
        // genuinely is not there, so `AppError::from` produces the same 404
        // without matching on the rendered message.
        Err(error) => AppError::from(error).into_response(),
    }
}

/// One actionable error for a filesystem failure on a stored attachment.
///
/// The download half is the mirror of [`upload_path_error`]: `local_path`
/// resolves the file from the row's `blob_key` inside the storage backend, so
/// the path exists nowhere in the request or the response. A bare `?` on the
/// open handed the operator an errno against a file only the server can name —
/// exactly what a repo_root bind-mounted from a foreign uid produces.
fn download_path_error(path: &std::path::Path, error: &std::io::Error) -> anyhow::Error {
    rg_core::platform::fs::path_error(
        "attachment file",
        path,
        error,
        rg_core::platform::fs::BLOB_STORAGE_HINT,
    )
}

async fn stream_attachment(
    state: &AppState,
    attachment: &rg_db::entities::attachment::Model,
    asked: &Asked,
) -> anyhow::Result<Response> {
    let key = rg_core::blob_storage::BlobKey::new(attachment.blob_key.clone())?;
    let idle_secs = state.http_idle_timeout_secs;
    let what = format!("attachment {}", attachment.id);
    let mut response = if let Some(path) = state.blob_storage.local_path(&key) {
        let file = StoredFile {
            path: path.clone(),
            sha256: attachment.sha256.clone(),
            packing: Packing::None,
            what,
        };
        state
            .checked_files
            .send(file, asked, idle_secs)
            .await
            .map_err(|error| download_path_error(&path, &error))?
    } else {
        let data = state.blob_storage.get(&key).await?;
        stored_file::send_bytes(data, attachment.sha256.as_deref(), &what, asked, idle_secs)?
    };
    rg_db::ops::attachment_ops::increment_download_count(&state.db, attachment.id).await?;

    // The part's own `Content-Type` is the uploader's word; only a passive
    // one is passed through (card_36b620ab3467). The name goes through the
    // shared builder: the hand-rolled `safe_name` escaped the quoting
    // characters and stopped there, so an uploaded file named in anything but
    // ASCII was served with no `Content-Disposition` at all.
    crate::content_disposition::apply_download_headers(
        response.headers_mut(),
        crate::content_disposition::served_upload_type(&attachment.content_type),
        Some(&attachment.filename),
    );
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
/// `user_id` arrives from the handler's [`RepoAuthRead`] argument, for the same
/// reason [`create`] takes it that way: the session is what the route table
/// declares, so it has to be a type in the signature rather than a line in the
/// body. `DELETE` carries no body to trip over, so nothing *visibly* broke —
/// but on a public repository `RepoRead` admitted an anonymous caller into the
/// handler and only the first statement turned them away.
async fn delete(
    state: &AppState,
    repo_model: rg_db::entities::repository::Model,
    user_id: i64,
    _owner: &str,
    _repo_name: &str,
    kind: TargetKind,
    target_id: i64,
    attachment_id: i64,
) -> Response {
    let (repo, target) = match resolve(state, repo_model, kind, target_id).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    // A check that could not run is not a check that said "no": while the
    // database was down `unwrap_or(false)` answered 403 to the repository's own
    // writers, so the failure read as the caller's fault.
    let can_write = match repo_access::may_write(state, &repo, Some(user_id)).await {
        Ok(allowed) => allowed,
        Err(error) => return error.into_response(),
    };
    if user_id != target.author_id && !can_write {
        return AppError::forbidden("write access denied").into_response();
    }
    match rg_core::attachment::delete_attachment(
        &state.db,
        state.blob_storage.as_ref(),
        repo.id,
        target.target,
        attachment_id,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// Scope the attachment target to the repository the caller was already
/// admitted to. The read gate itself now lives in the handler signature
/// (`RepoRead`), so this only has to resolve the target inside `repo`.
async fn resolve(
    state: &AppState,
    repo: rg_db::entities::repository::Model,
    kind: TargetKind,
    target_id: i64,
) -> Result<(rg_db::entities::repository::Model, ResolvedTarget), AppError> {
    let target = match kind {
        TargetKind::Issue => {
            let issue =
                rg_db::ops::issue_ops::find_by_repo_and_number(&state.db, repo.id, target_id)
                    .await
                    .map_err(AppError::from)?
                    .ok_or_else(|| AppError::not_found("issue not found"))?;
            ResolvedTarget {
                target: AttachmentTarget::Issue(issue.id),
                author_id: issue.author_id,
            }
        }
        TargetKind::PullRequest => {
            let pull = rg_db::ops::pull_request_ops::find_by_repo_and_number(
                &state.db, repo.id, target_id,
            )
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::not_found("pull request not found"))?;
            ResolvedTarget {
                target: AttachmentTarget::PullRequest(pull.id),
                author_id: pull.author_id,
            }
        }
        TargetKind::IssueComment => {
            let comment = rg_db::ops::issue_comment_ops::find_by_id(&state.db, target_id)
                .await
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::not_found("comment not found"))?;
            let issue = rg_db::ops::issue_ops::find_by_id(&state.db, comment.issue_id)
                .await
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::not_found("comment not found"))?;
            if issue.repo_id != repo.id {
                return Err(AppError::not_found("comment not found"));
            }
            ResolvedTarget {
                target: AttachmentTarget::IssueComment(comment.id),
                author_id: comment.author_id,
            }
        }
        TargetKind::ReviewComment => {
            let comment = rg_db::ops::review_comment_ops::find_by_id(&state.db, target_id)
                .await
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::not_found("comment not found"))?;
            let pull = rg_db::ops::pull_request_ops::find_by_id(&state.db, comment.pr_id)
                .await
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::not_found("comment not found"))?;
            if pull.repo_id != repo.id {
                return Err(AppError::not_found("comment not found"));
            }
            ResolvedTarget {
                target: AttachmentTarget::ReviewComment(comment.id),
                author_id: comment.author_id,
            }
        }
    };
    Ok((repo, target))
}

fn response(
    owner: &str,
    repo: &str,
    kind: TargetKind,
    target_id: i64,
    attachment: rg_db::entities::attachment::Model,
) -> AttachmentResponse {
    let base = match kind {
        TargetKind::Issue => format!("/api/v1/repos/{owner}/{repo}/issues/{target_id}/assets"),
        TargetKind::PullRequest => format!("/api/v1/repos/{owner}/{repo}/pulls/{target_id}/assets"),
        TargetKind::IssueComment => {
            format!("/api/v1/repos/{owner}/{repo}/issues/comments/{target_id}/assets")
        }
        TargetKind::ReviewComment => {
            format!("/api/v1/repos/{owner}/{repo}/pulls/comments/{target_id}/assets")
        }
    };
    AttachmentResponse {
        id: attachment.id,
        uuid: attachment.uuid,
        name: attachment.filename,
        size: attachment.size,
        content_type: attachment.content_type,
        download_count: attachment.download_count,
        created_at: attachment.created_at,
        browser_download_url: format!("{base}/{}", attachment.id),
        sha256: attachment.sha256,
    }
}

#[cfg(test)]
mod upload_path_error_tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{FromRequest, Multipart};
    use axum::http::header;
    use std::convert::Infallible;

    /// The staging path is `repo_root/.tmp/attachments/<uuid>.upload`, built
    /// from a freshly generated UUID inside the handler: it appears in neither
    /// the request nor the response, so an errno on its own is unactionable.
    #[test]
    fn staging_failure_names_the_directory_and_the_remedy() {
        let temp = tempfile::tempdir().unwrap();
        // A regular file where `.tmp/` belongs fails directory creation
        // deterministically, independent of the uid the tests run as.
        let blocker = temp.path().join(".tmp");
        std::fs::write(&blocker, "not a directory").unwrap();
        let upload_dir = blocker.join("attachments");
        let error = std::fs::create_dir_all(&upload_dir).unwrap_err();

        let AppError::InternalError(rendered) =
            upload_path_error("attachment staging directory", &upload_dir, &error)
        else {
            panic!("a filesystem failure while staging an upload must stay a 500");
        };

        assert!(
            rendered.contains(&upload_dir.display().to_string()),
            "{rendered}"
        );
        assert!(
            rendered.contains("attachment staging directory"),
            "{rendered}"
        );
        assert!(rendered.contains(".tmp/attachments/"), "{rendered}");
    }

    /// The download half: the stored file is resolved from the row's
    /// `blob_key`, so a bare `?` on the open left the operator with an errno
    /// and no file — the same blind spot the upload half already fixed.
    #[test]
    fn download_failure_names_the_file_and_the_remedy() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("attachments").join("gone.bin");
        let error = std::fs::File::open(&missing).unwrap_err();

        let rendered = format!("{:#}", download_path_error(&missing, &error));

        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("attachment file"), "{rendered}");
        assert!(rendered.contains("[server].repo_root"), "{rendered}");
    }

    #[tokio::test]
    async fn chunked_multipart_overflow_is_413_and_removes_the_partial_spool() {
        const BOUNDARY: &str = "plombir-git-boundary";
        let head = axum::body::Bytes::from_static(
            b"--plombir-git-boundary\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"report.txt\"\r\nContent-Type: text/plain\r\n\r\nabc",
        );
        let tail = axum::body::Bytes::from_static(b"de\r\n--plombir-git-boundary--\r\n");
        let transport_limit = head.len() + 1;
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        sender.send(Ok::<_, Infallible>(head)).await.unwrap();
        let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver));
        let body = Body::new(http_body_util::Limited::new(body, transport_limit));
        let request = axum::http::Request::builder()
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .unwrap();
        let mut multipart = Multipart::from_request(request, &()).await.unwrap();
        let field = tokio::time::timeout(std::time::Duration::from_secs(1), multipart.next_field())
            .await
            .expect("multipart headers should not wait for the next body frame")
            .unwrap()
            .unwrap();
        sender.send(Ok(tail)).await.unwrap();
        drop(sender);
        let root = tempfile::tempdir().unwrap();
        let upload_path = root.path().join("partial.upload");

        let error = stage_attachment_field(field, &upload_path)
            .await
            .unwrap_err();

        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(error.to_string().contains("configured request-body limit"));
        assert!(
            !upload_path.exists(),
            "a refused multipart upload left its partial spool behind"
        );
    }
}

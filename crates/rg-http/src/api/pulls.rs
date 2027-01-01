//! REST API handlers for Pull Requests.

use anyhow::Context as _;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};

use rg_core::pull_request::merge_queue::CancelOutcome;

use crate::agent_scope::TokenGrant;
use crate::api::repo_access::{self, RepoAuthRead, RepoRead, RepoWrite};
use crate::error::AppError;
use crate::pagination::{PaginatedResponse, PaginationParams};
use crate::AppState;

/// The paths a pull request changes, those too that its diff does not list.
async fn changed_paths_of(
    state: &AppState,
    repo_path: &std::path::Path,
    repo_id: i64,
    number: i64,
) -> anyhow::Result<rg_core::pull_request::ChangedPaths> {
    let diff =
        rg_core::pull_request::compute_diff(&state.db, &state.repo_root, repo_id, number).await?;
    if !diff.completeness.files_complete {
        return rg_core::pull_request::changed_paths(repo_path, &diff.base_sha, &diff.head_sha)
            .await;
    }
    Ok(rg_core::pull_request::ChangedPaths {
        paths: diff
            .files_changed
            .into_iter()
            .map(|file| file.path)
            .collect(),
        complete: true,
    })
}

/// Ask whom CODEOWNERS names for what `pr` changes to review it. The repository
/// stays where it is meanwhile, and a rename under way is waited for: nobody asks
/// them later.
async fn ask_code_owners(
    state: &AppState,
    repository: &rg_db::entities::repository::Model,
    pr: &rg_db::entities::pull_request::Model,
    asked_by: i64,
) -> anyhow::Result<rg_core::review::codeowners::CodeownerRequestOutcome> {
    let place =
        rg_core::repo::service::keep_storage_for_upload(&state.db, &state.repo_root, repository.id)
            .await?;
    let repo_path = state
        .repo_root
        .join(format!("{}/{}.git", place.owner, place.name));
    let asking = async {
        let paths = changed_paths_of(state, &repo_path, repository.id, pr.number)
            .await
            .context("list what the pull request changes")?;
        rg_core::review::codeowners::request_codeowners(
            &state.db_pools(),
            &repo_path,
            &pr.base_branch,
            &paths,
            repository,
            pr.id,
            pr.author_id,
            asked_by,
        )
        .await
    };
    place.lock.scope(asking).await
}

/// Run the post-push hooks for the base-branch move a merge just made.
///
/// The seam itself lives on [`AppState::spawn_merge_push_hooks`] — every
/// ref-moving path of this crate shares it (card_73a1ec5b32f3). This wrapper is
/// only the `Option` → `Vec` adapter for the single-merge callers below.
fn spawn_hooks_for_merge(
    state: &AppState,
    actor_id: i64,
    base_ref_update: Option<rg_core::pull_request::MergedRef>,
) {
    state.spawn_merge_push_hooks(Some(actor_id), base_ref_update.into_iter().collect());
}

// ── Request / Response types ────────────────────────────────────────────

/// A pull request as a reader is shown it: the row, plus who opened it.
///
/// The row carries `author_id` only, and the listing and detail pages render
/// `author` — which no response carried, so every pull request read as opened
/// by "unknown". With bot accounts the name matters twice over: an agent's pull
/// request has to say it is the agent's, and on whose behalf.
#[derive(Serialize)]
pub struct PullRequestResponse {
    #[serde(flatten)]
    pub pr: rg_core::pull_request::PullRequestWithLabels,
    pub author: Option<String>,
    /// When the author is a bot, the person it acts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    /// `owner/name` of the fork `head_branch` is in, for a caller who may read
    /// it. A fork's branch may be called as the base is, and without this the
    /// two cannot be told apart. Absent when `head_repo_id` is null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_repository: Option<String>,
    /// Who the pull request was assigned to on the platform it was imported
    /// from, and whose review it was still asking for there — bylines, not
    /// local accounts (card_f6c67a05c6b0). Answered on the pull request
    /// itself, left out of listings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub original_assignees: Vec<super::issues::ImportedPerson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub original_reviewers: Vec<super::issues::ImportedPerson>,
    /// The pull request's page in the web app, when `external_url` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    /// Its head holds what an agent run wrote, so its CI waits for a person to
    /// approve each head, as a fork's does (ADR-0001 D4,
    /// `rg_core::pull_request::ci::holds_agent_writes`). Answered on the pull
    /// request itself, left out of listings.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub agent_written: bool,
    /// Its merge was interrupted and nobody can tell whether it took place, so it
    /// stays `merging` until a person closes or opens it
    /// (`rg_core::pull_request::merge_is_undecided`). Answered on the pull
    /// request itself, left out of listings.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub merge_undecided: bool,
}

/// OpenAPI schema for a pull request response.
///
/// Matches the serialized shape of [`PullRequestResponse`], documenting
/// `labels` (JSON-encoded array of canonical label names from `pr_labels`, or
/// `null` when empty, matching issues) and marking legacy `reviewer_id` as
/// deprecated and always `null`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = PullRequestResponse)]
pub struct PullRequestApiResponse {
    pub id: i64,
    pub repo_id: i64,
    pub number: i64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub is_draft: bool,
    pub auto_merge_enabled: bool,
    pub auto_merge_strategy: Option<String>,
    pub auto_merge_enabled_by_id: Option<i64>,
    pub auto_merge_enabled_at: Option<chrono::DateTime<chrono::Utc>>,
    pub author_id: i64,
    pub original_author: Option<String>,
    pub original_author_id: Option<i64>,
    pub original_service: Option<String>,
    /// Deprecated; always `null`. Requested reviewers are managed through
    /// `/repos/{owner}/{name}/pulls/{number}/reviewers`.
    #[schema(deprecated = true, nullable = true)]
    pub reviewer_id: Option<i64>,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: Option<String>,
    pub merge_strategy: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub base_sha: Option<String>,
    pub head_repo_id: Option<i64>,
    pub head_is_external: bool,
    pub ci_approved_sha: Option<String>,
    pub ci_approved_by: Option<i64>,
    pub ci_approved_at: Option<chrono::DateTime<chrono::Utc>>,
    pub milestone_id: Option<i64>,
    /// JSON-encoded array of canonical label names (for example `["bug"]`), or
    /// `null` when the pull request has no labels; matches issue responses.
    pub labels: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub closed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub merged_at: Option<chrono::DateTime<chrono::Utc>>,
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub agent_written: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub merge_undecided: bool,
}

/// Who asks for a pull request, which decides whether they are told what fork
/// it comes from: whoever reads a repository need not read every fork of it.
#[derive(Clone, Copy)]
struct Reader<'a> {
    id: Option<i64>,
    grant: Option<&'a TokenGrant>,
}

impl Reader<'_> {
    async fn names_of_forks(
        self,
        state: &AppState,
        prs: &[rg_db::entities::pull_request::Model],
    ) -> Result<std::collections::HashMap<i64, String>, AppError> {
        let mut forks: Vec<i64> = prs
            .iter()
            .filter_map(|pr| pr.head_repo_id)
            .filter(|fork| {
                self.grant
                    .is_none_or(|grant| grant.admits_repository(*fork))
            })
            .collect();
        forks.sort_unstable();
        forks.dedup();
        if forks.is_empty() {
            return Ok(Default::default());
        }
        Ok(super::bots::repository_full_names(state, self.id, &forks).await?)
    }
}

async fn prs_with_authors(
    state: &AppState,
    links: &crate::html_url::Links<'_>,
    reader: Reader<'_>,
    prs: Vec<rg_db::entities::pull_request::Model>,
) -> Result<Vec<PullRequestResponse>, AppError> {
    let db = &state.db;
    let forks = reader.names_of_forks(state, &prs).await?;
    let mut names = super::author_names::AuthorNames::default();
    names
        .prefetch(db, prs.iter().map(|pr| pr.author_id))
        .await?;
    let prs = rg_core::pull_request::prs_with_labels(db, prs)
        .await
        .map_err(AppError::from)?;
    let mut responses = Vec::with_capacity(prs.len());
    for pr in prs {
        let (author, author_bot_owner) = names.author(db, pr.pr.author_id).await?;
        responses.push(PullRequestResponse {
            html_url: links.pull(pr.pr.number),
            head_repository: pr
                .pr
                .head_repo_id
                .and_then(|fork| forks.get(&fork).cloned()),
            pr,
            author,
            author_bot_owner,
            original_assignees: Vec::new(),
            original_reviewers: Vec::new(),
            agent_written: false,
            merge_undecided: false,
        });
    }
    Ok(responses)
}

async fn pr_with_author(
    state: &AppState,
    links: &crate::html_url::Links<'_>,
    reader: Reader<'_>,
    pr: rg_db::entities::pull_request::Model,
) -> Result<PullRequestResponse, AppError> {
    let mut responses = prs_with_authors(state, links, reader, vec![pr]).await?;
    Ok(responses.remove(0))
}

#[derive(Deserialize)]
pub struct CreatePrRequest {
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// Head branch reference. Supports "owner:branch" for fork PRs, or just "branch" for same-repo.
    pub head: String,
    pub base: String,
    #[serde(default)]
    pub draft: bool,
    /// The milestone it is opened in. Naming the key at all, `null` included,
    /// takes write access to the repository.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub milestone_id: Option<Option<i64>>,
    /// Label names to attach on open. Naming the key (even `[]`) takes write
    /// access to the base repository; an unknown or foreign label is `404`.
    #[serde(default)]
    pub labels: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct UpdatePrRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
    // `null` takes it out of its milestone; an absent key leaves it alone.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub milestone_id: Option<Option<i64>>,
    /// Replace the pull request's labels (`[]` clears all; absent leaves them
    /// alone). Takes write access to the base repository; unknown/foreign → `404`.
    #[serde(default)]
    pub labels: Option<Vec<String>>,
}

/// The body of `POST …/pulls/{number}/ci-approval`.
#[derive(Deserialize)]
pub struct ApproveCiRequest {
    /// The full SHA of the head the approver reviewed. When it is not the pull
    /// request's head any more the answer is `409`, and `400` without it;
    /// nothing is approved either way. Optional here so that the refusal can say
    /// what to send.
    #[serde(default)]
    pub head_sha: Option<String>,
}

#[derive(Deserialize)]
pub struct MergePrRequest {
    /// merge / squash / rebase
    pub strategy: String,
    /// Delete the head branch once the merge has landed — kept, with the
    /// reason in `head_branch_kept`, when a rule or another open pull request
    /// needs it (card_2060696224ff).
    #[serde(default)]
    pub delete_head_branch: bool,
    /// The full SHA of the head whoever merges has seen. `sha` is what GitHub
    /// calls it. Without it the current head is meant.
    #[serde(default, alias = "sha")]
    pub head_sha: Option<String>,
}

/// What `PUT …/auto-merge` and `PUT …/merge-queue` take.
#[derive(Deserialize)]
pub struct EnableAutoMergeRequest {
    /// merge / squash / rebase
    pub strategy: String,
    /// The full SHA of the head whoever asks for the merge has seen. Without it
    /// the current head is meant.
    #[serde(default)]
    pub head_sha: Option<String>,
}

#[derive(Serialize)]
pub struct MergeQueueEntryResponse {
    pub id: i64,
    pub position: usize,
    pub pr_id: i64,
    pub pr_number: i64,
    pub title: String,
    pub strategy: String,
    pub status: String,
    pub enqueued_by_id: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Why no pipeline checks the merge itself: no CI file names `merge_group`.
    /// Until the queue has built the merge, that is as the base branch has them.
    /// Absent when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_pipeline: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    /// `open`, `closed`, `merged`, or `all`. Absent lists every pull request;
    /// anything else is a `400` (card_8d29eeb02ee1).
    #[param(schema_with = crate::api::list_state::pull_request_states)]
    pub state: Option<String>,
    /// Legacy comma-separated label filter; repeated `label` wins when given.
    #[serde(default)]
    pub labels: Option<String>,
    /// Filter to pull requests assigned to this milestone id. A milestone from
    /// another repository matches no pull requests here, identical to a
    /// nonexistent id.
    #[serde(default)]
    pub milestone_id: Option<i64>,
    #[serde(flatten)]
    #[param(ignore)]
    pub pagination: PaginationParams,
}

// ── PR handlers ─────────────────────────────────────────────────────────

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("label" = Option<Vec<String>>, Query, description = "Filter by label name, one name per occurrence — repeat the key to AND several. Wins over `labels` when both are given."),
        ListQuery,
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_prs(
    State(state): State<AppState>,
    RepoRead { repo: repository }: RepoRead,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    Query(raw_query): Query<Vec<(String, String)>>,
    Query(params): Query<ListQuery>,
) -> impl IntoResponse {
    let reader = Reader {
        id: super::auth::extract_user_id(&headers, &state.jwt_secret),
        grant: grant.as_deref(),
    };
    let state_filter = match rg_core::list_state::parse_or(
        params.state.as_deref(),
        rg_core::list_state::ALL,
        &rg_core::list_state::PULL_REQUEST_STATES,
    ) {
        Ok(state) => state,
        Err(error) => return AppError::from(error).into_response(),
    };
    let pagination = params.pagination.clamp();
    let label_names = super::issues::label_filter(&raw_query, params.labels.as_deref());
    let listed = if !label_names.is_empty() {
        rg_core::pull_request::list_prs_filtered_by_labels(
            &state.db,
            repository.id,
            state_filter,
            params.milestone_id,
            &label_names,
            pagination.offset(),
            pagination.limit(),
        )
        .await
    } else {
        rg_core::pull_request::list_prs_paginated(
            &state.db,
            repository.id,
            state_filter,
            params.milestone_id,
            pagination.offset(),
            pagination.limit(),
        )
        .await
    };
    match listed {
        Ok((data, total)) => match prs_with_authors(
            &state,
            &crate::html_url::Links::new(&state, &owner, &repo),
            reader,
            data,
        )
        .await
        {
            Ok(data) => (
                StatusCode::OK,
                Json(PaginatedResponse::new(data, &pagination, total as u64)),
            )
                .into_response(),
            Err(error) => error.into_response(),
        },
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "The pull request. `head_repository` is the `owner/name` of the fork `head_branch` is in, for a caller who may read it. `state` is `merging` while a merge is under way; `merge_undecided` is `true` when one was interrupted and the server cannot tell whether it took place, so that somebody has to set the state. `reviewer_id` is deprecated and always `null`.", body = PullRequestApiResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_pr(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repository }: RepoRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    let reader = Reader {
        id: super::auth::extract_user_id(&headers, &state.jwt_secret),
        grant: grant.as_deref(),
    };
    match rg_core::pull_request::get_pr(&state.db, repository.id, number).await {
        Ok(pr) => {
            // Asked of the row as stored: the masking below replaces a head
            // branch the run may not read, and this answer reads that branch.
            let agent_written =
                match rg_core::pull_request::ci::holds_agent_writes(&state.db, &pr).await {
                    Ok(held) => held,
                    Err(error) => return AppError::from(error).into_response(),
                };
            let merge_undecided = match rg_core::pull_request::merge_is_undecided(
                &state.db,
                &state.repo_root,
                &repository,
                &pr,
            )
            .await
            {
                Ok(undecided) => undecided,
                // The pull request can be shown all the same.
                Err(error) => {
                    tracing::warn!(
                        pr_id = pr.id,
                        error = %format!("{error:#}"),
                        "could not tell whether an interrupted merge waits for a person"
                    );
                    false
                }
            };
            // An agent run reads the pull request's text only when it is the
            // run's own or its author can write — a fork author's description
            // is a stranger's (card_f913f12a2bce).
            let pr = match rg_core::agent::trust::RunReader::for_request(
                &state.db,
                &repository,
                [pr.author_id],
            )
            .await
            {
                Ok(Some(reader)) => reader.pull_request(pr),
                Ok(None) => pr,
                Err(error) => return AppError::from(error).into_response(),
            };
            let pr_id = pr.id;
            let mut pr = match pr_with_author(
                &state,
                &crate::html_url::Links::new(&state, &owner, &repo),
                reader,
                pr,
            )
            .await
            {
                Ok(pr) => pr,
                Err(error) => return error.into_response(),
            };
            match super::issues::imported_people(
                &state.db,
                rg_db::ops::imported_assignment_ops::AssignedObject::PullRequest(pr_id),
            )
            .await
            {
                Ok((assignees, reviewers)) => {
                    pr.original_assignees = assignees;
                    pr.original_reviewers = reviewers;
                }
                Err(error) => return error.into_response(),
            }
            // The page offers the CI approval an agent's head waits for; until
            // it knew, only a fork's head had the button, and an agent's pull
            // request waited for an approval nobody could give from the UI.
            pr.agent_written = agent_written;
            pr.merge_undecided = merge_undecided;
            (StatusCode::OK, Json(pr)).into_response()
        }
        // `AppError::from`, not `not_found`: only a `rg_core::error::NotFound`
        // means the PR is absent. A failed lookup stays a 5xx and keeps its
        // detail in the operator log instead of in the response body.
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value, description = "`{title, body, head, base, draft, milestone_id, labels}`; `head` is a branch or `owner:branch` of a fork. `milestone_id` and `labels` take write access to the base repository"),
    responses(
        (status = 201, description = "Created", body = PullRequestApiResponse),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "`milestone_id` or `labels` without write access to the repository, or a private head repository the caller may not write to", body = serde_json::Value),
        (status = 404, description = "No such repository, milestone, or label in it", body = serde_json::Value),
    ),
)]
pub async fn create_pr(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    grant: Option<Extension<TokenGrant>>,
    // The head names its own repository when it is a fork, and that one is
    // gated by the extractor — read access to the base is not read access to a
    // fork of it (card_bb2ef2307588).
    repo_access::PullHead {
        branch: head_branch,
        fork: head_repo,
        inner: Json(req),
    }: repo_access::PullHead<Json<CreatePrRequest>>,
) -> impl IntoResponse {
    let repo_id = repo_model.id;
    let head_repo_id = head_repo.map(|head_repo| head_repo.id);

    if req.head.trim().is_empty() || req.base.trim().is_empty() {
        return AppError::bad_request("head and base branches are required").into_response();
    };

    // Opening a pull request takes read access; planning what goes into a
    // milestone or setting labels does not come with it, as for an issue.
    if req.milestone_id.is_some() || req.labels.is_some() {
        match repo_access::may_write(&state, &repo_model, Some(user_id)).await {
            Ok(true) => {}
            Ok(false) => {
                return if req.milestone_id.is_some() {
                    milestone_takes_write_access().into_response()
                } else {
                    labels_take_write_access().into_response()
                };
            }
            Err(e) => return e.into_response(),
        }
    }
    let milestone_id = req.milestone_id.flatten();
    if let Some(milestone_id) = milestone_id {
        if let Err(e) = super::issues::milestone_in_repo(&state, repo_id, milestone_id).await {
            return e.into_response();
        }
    }

    {
        {
            // Tracked: it holds the head on a ref of its own until the row is
            // written, and a client that hangs up must not leave that ref behind.
            let owned_state = state.clone();
            let created = state
                .tracked_ref_operation(async move {
                    rg_core::pull_request::create_pr(
                        &owned_state.db_pools(),
                        &owned_state.repo_root,
                        repo_id,
                        user_id,
                        req.title,
                        req.body,
                        head_branch,
                        req.base,
                        head_repo_id,
                        req.draft,
                        milestone_id,
                        req.labels,
                        Some(&owned_state.delivery_tracker),
                    )
                    .await
                })
                .await;
            match created {
                Ok(pr) => {
                    // Counted by `pull_request::service::insert_with_repo_number`,
                    // not here — same reason as issues: the import subsystem
                    // reaches that allocator and never this handler.
                    // The `pull_request` CI event. Nothing emitted it before
                    // card_074d93bfe327, so a repository whose CI is a single
                    // `.gitea/workflows/pr.yml` with `on: pull_request` got a
                    // matcher that handled the event, unit tests that covered
                    // it, and no pipeline ever.
                    state.spawn_pull_request_ci_for_action(
                        pr.clone(),
                        Some(rg_core::pull_request::ci::PR_ACTION_OPENED),
                        Some(user_id),
                    );
                    // CODEOWNERS is advisory: a malformed/missing file or an
                    // unavailable diff must not prevent PR creation.
                    match ask_code_owners(&state, &repo_model, &pr, user_id).await {
                        Ok(outcome) => {
                            log_codeowners_diagnostics(pr.id, &outcome.diagnostics);
                        }
                        Err(error) => tracing::warn!(
                            pr_id = pr.id,
                            error = %format!("{error:#}"),
                            "CODEOWNERS reviewer request failed"
                        ),
                    }
                    let reader = Reader {
                        id: Some(user_id),
                        grant: grant.as_deref(),
                    };
                    match pr_with_author(
                        &state,
                        &crate::html_url::Links::new(&state, &owner, &repo),
                        reader,
                        pr,
                    )
                    .await
                    {
                        Ok(pr) => (StatusCode::CREATED, Json(pr)).into_response(),
                        Err(error) => error.into_response(),
                    }
                }
                // `create_pr` marks the two client-side rejections (empty title,
                // head == base) with `InvalidRequest`; its git reads and inserts
                // are ours and now keep their 5xx instead of being reported as a
                // malformed request the caller can never fix.
                Err(e) => AppError::from(e).into_response(),
            }
        }
    }
}

fn log_codeowners_diagnostics(
    pr_id: i64,
    diagnostics: &[rg_core::review::codeowners::CodeownersDiagnostic],
) {
    for diagnostic in diagnostics {
        tracing::warn!(
            pr_id,
            line = diagnostic.line,
            declaration = %diagnostic.declaration,
            reason = %diagnostic.reason,
            "CODEOWNERS declaration ignored"
        );
    }
}

/// Delete a pull request with its reviews, review comments, timeline and
/// attachments, cancelling its CI and a queued merge — repository
/// administrators only (card_ee4f318c50f1). A merged pull request, or one
/// being merged, is refused with `409`: its commits are in the base branch.
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/{number}",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "pull request number"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Not a repository administrator", body = serde_json::Value),
        (status = 404, description = "No such pull request", body = serde_json::Value),
        (status = 409, description = "Merged, or being merged", body = serde_json::Value),
    ),
)]
pub async fn delete_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, name, number)): Path<(String, String, i64)>,
    repo_access::RepoAdmin { repo, actor_id }: repo_access::RepoAdmin,
) -> impl IntoResponse {
    use rg_core::issue::moderation::PullRequestRemoval;

    match rg_core::issue::moderation::delete_pull_request(
        &state.db_pools(),
        state.blob_storage.as_ref(),
        &state.repo_root,
        &repo,
        number,
        actor_id,
        Some(&state.delivery_tracker),
    )
    .await
    {
        Ok(PullRequestRemoval::Merged(merged)) => {
            spawn_hooks_for_merge(&state, actor_id, merged.base_ref_update);
            AppError::conflict(
                "this pull request was merged already; the server had not recorded it yet",
            )
            .into_response()
        }
        Ok(PullRequestRemoval::Deleted(pr)) => {
            let actor =
                rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, actor_id).await;
            rg_core::audit::record(
                &state.db,
                &actor,
                "pull_request.delete",
                Some("pull_request"),
                Some(pr.id),
                Some(&format!("{owner}/{name}!{number}")),
                Some(&headers),
                Some(serde_json::json!({
                    "title": pr.title,
                    "author_id": pr.author_id,
                    "state": pr.state,
                })),
            )
            .await;
            state.wake_merge_queue(repo).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/pulls/{number}",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value, description = "`{title, body, state, draft, milestone_id, labels}`, each of them optional. `milestone_id` and `labels` take write access to the base repository; `null` clears the milestone and `[]` clears all labels"),
    responses(
        (status = 200, description = "Updated", body = PullRequestApiResponse),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Neither the author nor a writer of the repository, or `milestone_id`/`labels` without write access", body = serde_json::Value),
        (status = 404, description = "No such pull request, milestone, or label in the repository", body = serde_json::Value),
        (status = 409, description = "The draft status of a pull request that is not open, or the state of one that is being merged or was merged already", body = serde_json::Value),
    ),
)]
pub async fn update_pr(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    grant: Option<Extension<TokenGrant>>,
    Json(req): Json<UpdatePrRequest>,
) -> impl IntoResponse {
    let existing = match rg_core::pull_request::get_pr(&state.db, repo_model.id, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    // `unwrap_or(false)` here told a repository writer "you may not update this
    // PR" whenever the permission query failed — a 403 that no retry or new
    // token can clear, for a failure that was ours.
    let can_write = match repo_access::may_write(&state, &repo_model, Some(actor_id)).await {
        Ok(allowed) => allowed,
        Err(e) => return e.into_response(),
    };
    if existing.author_id != actor_id && !can_write {
        return AppError::forbidden("only the PR author or a repository writer may update this PR")
            .into_response();
    }
    // The author may edit their own pull request, but not plan or label it.
    if (req.milestone_id.is_some() || req.labels.is_some()) && !can_write {
        return if req.milestone_id.is_some() {
            milestone_takes_write_access().into_response()
        } else {
            labels_take_write_access().into_response()
        };
    }
    if let Some(milestone_id) = req.milestone_id.flatten() {
        if let Err(e) = super::issues::milestone_in_repo(&state, repo_model.id, milestone_id).await
        {
            return e.into_response();
        }
    }
    if req.state.as_deref() == Some("merged") {
        return AppError::bad_request("use the merge endpoint to merge a pull request")
            .into_response();
    }

    // Held until the new state is written: a merge may not begin in between.
    let _no_merge = match &req.state {
        None => None,
        Some(_) => match rg_core::pull_request::begin_state_change(
            &state.db_pools(),
            &state.repo_root,
            existing.id,
            Some(&state.delivery_tracker),
        )
        .await
        {
            Ok(rg_core::pull_request::StateChange::Allowed(lock)) => Some(lock),
            Ok(rg_core::pull_request::StateChange::Merged(merged)) => {
                spawn_hooks_for_merge(&state, actor_id, merged.base_ref_update);
                return AppError::conflict(
                    "this pull request was merged already; the server had not recorded it yet",
                )
                .into_response();
            }
            Err(e) => return AppError::from(e).into_response(),
        },
    };

    match rg_core::pull_request::update_pr(
        &state.db_pools(),
        &state.repo_root,
        repo_model.id,
        number,
        req.title,
        req.body,
        req.state,
        req.draft,
        req.milestone_id,
        req.labels,
        actor_id,
        Some(&state.delivery_tracker),
    )
    .await
    {
        Ok(updated) => {
            // Reopening is a `pull_request` event of its own: trigger CI only
            // when this request itself moved the PR into `open`.
            if updated.reopened {
                state.spawn_pull_request_ci_for_action(
                    updated.pull_request.clone(),
                    Some(rg_core::pull_request::ci::PR_ACTION_REOPENED),
                    Some(actor_id),
                );
            }
            // Marking a draft pull request ready for review fires the
            // `ready_for_review` activity type only when this request itself
            // moved `is_draft` from `true` to `false` under lock (matched only
            // by workflows that opt into it via `pull_request.types:`).
            if updated.draft_changed == Some(false) && updated.pull_request.state == "open" {
                state.spawn_pull_request_ci_for_action(
                    updated.pull_request.clone(),
                    Some(rg_core::pull_request::ci::PR_ACTION_READY_FOR_REVIEW),
                    Some(actor_id),
                );
            }
            // It may stand in the merge queue, which takes neither.
            if updated.closed || updated.draft_changed == Some(true) {
                state.wake_merge_queue(repo_model).await;
            }
            let reader = Reader {
                id: Some(actor_id),
                grant: grant.as_deref(),
            };
            match pr_with_author(
                &state,
                &crate::html_url::Links::new(&state, &owner, &repo),
                reader,
                updated.pull_request,
            )
            .await
            {
                Ok(pr) => (StatusCode::OK, Json(pr)).into_response(),
                Err(error) => error.into_response(),
            }
        }
        // A rejected title or an unparseable state → 400 from the service's
        // own markers; a draft change on a PR that is no longer open → 409,
        // because reopening it makes the same call succeed; an absent PR →
        // 404; a failed write → 5xx.
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/diff",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "The changes between `base_sha` and `head_sha`. `truncated` says that a file or a patch was left out, `truncation_reason` why, and `files_complete` whether every changed file is listed; a file without its patch has `patch: null` and the reason in `patch_omitted`", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 503, description = "The fork of the head was renamed, transferred or deleted meanwhile; `Retry-After` says when to come again", body = serde_json::Value),
    ),
)]
pub async fn get_diff(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoRead { repo: repository }: RepoRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    // The diff reads the head repository's objects, which for a fork PR is a
    // repository the route layer never judged.
    if let Some(Extension(grant)) = grant.filter(|Extension(grant)| grant.is_repo_restricted()) {
        let pr = match rg_core::pull_request::get_pr(&state.db, repository.id, number).await {
            Ok(pr) => pr,
            Err(error) => return AppError::from(error).into_response(),
        };
        if let Err(error) = crate::agent_scope::confine_pull_request_head(
            Some(&grant),
            &headers,
            &pr,
            "pull_request_diff",
        )
        .await
        {
            return error.into_response();
        }
    }
    match rg_core::pull_request::compute_diff(&state.db, &state.repo_root, repository.id, number)
        .await
    {
        Ok(diff) => (StatusCode::OK, Json(diff)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

impl repo_access::HeadRefSource for repo_access::InQuery<CompareQuery> {
    fn head_ref(&self) -> &str {
        &self.0.head
    }
}

/// The answer to `milestone_id` from somebody who may not write to the
/// repository: the same for any value of it, before a milestone is looked up.
fn milestone_takes_write_access() -> AppError {
    AppError::forbidden("write access is required to choose the milestone of a pull request")
}

/// The answer to `labels` from somebody who may not write to the base
/// repository: identical for any value, before labels are looked up.
fn labels_take_write_access() -> AppError {
    AppError::forbidden("write access is required to set labels on a pull request")
}

impl repo_access::HeadRefSource for Json<CreatePrRequest> {
    fn head_ref(&self) -> &str {
        &self.0.head
    }
}

/// Query of a branch comparison.
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CompareQuery {
    /// The branch a pull request would merge into, or a tag or commit id of
    /// this repository.
    pub base: String,
    /// The branch it would bring: `branch`, or `owner:branch` of a fork. A tag
    /// or commit id of this repository is accepted too; a fork head is a branch.
    pub head: String,
}

/// Compare two branches before opening a pull request.
/// GET /api/v1/repos/:owner/:name/compare?base=&head=
///
/// The commits `head` adds since the merge base, and the diff a pull request
/// would show. A fork head is gated on its own read access — the same gate
/// its own pages pass through — and on the token's repository confinement:
/// read access to the base says nothing about a fork (card_87f9b1c97489).
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/compare",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        CompareQuery,
    ),
    responses(
        (status = 200, description = "The commits `head` adds, `total_commits` of them, and the changes with the same limits as `GET /pulls/{number}/diff`: see `truncated`, `truncation_reason`, `files_complete` and `patch_omitted` there", body = serde_json::Value),
        (status = 400, description = "A branch, tag or commit does not exist, or the head is not a readable fork", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "The token may not read the head repository", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = serde_json::Value),
        (status = 503, description = "The fork of the head was renamed, transferred or deleted meanwhile; `Retry-After` says when to come again", body = serde_json::Value),
    ),
)]
pub async fn compare(
    State(state): State<AppState>,
    RepoRead { repo: base_repo }: RepoRead,
    repo_access::PullHead {
        branch: head_branch,
        fork: head_repo,
        inner: repo_access::InQuery(query),
    }: repo_access::PullHead<repo_access::InQuery<CompareQuery>>,
) -> impl IntoResponse {
    match rg_core::pull_request::compare_branches(
        &state.db,
        &state.repo_root,
        &base_repo,
        &query.base,
        head_repo.as_ref(),
        &head_branch,
    )
    .await
    {
        Ok(comparison) => (StatusCode::OK, Json(comparison)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/merge",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value,
        description = "`strategy` (`merge`, `squash` or `rebase`). Optional: `delete_head_branch`, and `head_sha` (or `sha`), the full id of the head commit you have seen. Send it: if somebody pushes after you looked, the answer is `409` instead of a merge of commits nobody read. Without it the head at the time of the request is taken"),
    responses(
        (status = 200, description = "Merged", body = serde_json::Value),
        (status = 400, description = "Bad request, or `head_sha` is not a full commit id", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "The pull request is not in a state to be merged, or its head is not `head_sha` any more (`error.reason` is `head_moved`)", body = serde_json::Value),
        (status = 413, description = "The LFS objects a fork pull request brings do not fit the base repository's `[limits].repo_quota_mb` budget", body = serde_json::Value),
    ),
)]
pub async fn merge_pr(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repo_model,
        actor_id,
    }: RepoWrite,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    Json(req): Json<MergePrRequest>,
) -> impl IntoResponse {
    let strategy = match rg_core::pull_request::MergeStrategy::parse(&req.strategy) {
        Ok(strategy) => strategy,
        Err(error) => return AppError::bad_request(error).into_response(),
    };

    // Check branch protection before merging.
    //
    // Keep this as an early refusal for the REST path. The core merge service
    // repeats the check immediately before claiming the PR, so a future caller
    // cannot bypass protection and a rule change between these two reads fails
    // closed. The lookup may still not be `if let Ok(pr)`: a failed read is our
    // error, not permission to continue to the core call.
    let pr = match rg_core::pull_request::get_pr(&state.db, repo_model.id, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    if pr.is_draft {
        return AppError::conflict("draft pull requests cannot be merged").into_response();
    }
    // Merging a fork PR fetches the head repository's commits into the base:
    // a token confined to the base would otherwise read the head through it.
    if let Err(e) = crate::agent_scope::confine_pull_request_head(
        grant.as_ref().map(|Extension(grant)| grant),
        &headers,
        &pr,
        "merge_pr",
    )
    .await
    {
        return e.into_response();
    }
    // A token kept off protected branches may not merge into one, whatever the
    // rule below would say about its account (card_60a80311d512). Decided here,
    // where the caller *initiates* the merge, and not in `check_merge_allowed`:
    // that check also runs for merges the server performs on other people's
    // behalf — an auto-merge an approval completes, a queue pass — and a
    // narrowing meant for this caller must not fail those.
    // A token confined to some refs (one issued for an agent run) merges
    // nothing, into any branch (ADR-0001 D3).
    if let Err(e) = rg_core::auth::credential_context::refuse_write_scoped_merge(
        &state.db,
        repo_model.id,
        "merge_pr",
    )
    .await
    {
        return AppError::from(e).into_response();
    }
    if let Err(e) = rg_core::auth::credential_context::refuse_protected_write(
        &state.db,
        repo_model.id,
        &pr.base_branch,
    )
    .await
    {
        return AppError::from(e).into_response();
    }
    // Before the rules: they would judge a commit the caller did not mean. A pull
    // request that is over is refused for that below, whatever the request says.
    if matches!(pr.state.as_str(), "open" | "merging") {
        if let Err(e) = rg_core::pull_request::check_seen_head(&pr, req.head_sha.as_deref()) {
            return AppError::from(e).into_response();
        }
    }
    if let Err(e) = rg_core::branch_protection::service::check_merge_allowed(
        &state.db,
        &state.repo_root,
        repo_model.id,
        &pr.base_branch,
        pr.id,
    )
    .await
    {
        // A rule refusing the merge carries `rg_core::error::Forbidden` and
        // stays a 403; the check itself failing (the database, the pipeline
        // lookup) is ours and must not be dressed up as "you are not allowed".
        return AppError::from(e).into_response();
    }

    // One operation from here to the last thing the merge owes: the base branch
    // moves early in it, on a thread nothing can cancel, so a client that hangs
    // up must not take the pull request row, the hooks or the branch deletion
    // it asked for along (F76).
    let operation_state = state.clone();
    let delete_head_branch = req.delete_head_branch;
    let seen_head = req.head_sha;
    let merged = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            // `pr_merged` is recorded inside `rg_core::pull_request::merge_pr` so
            // the REST, auto-merge, and merge-queue paths all count through one
            // site.
            let result = rg_core::pull_request::merge_pr(
                &state.db_pools(),
                &state.repo_root,
                repo_model.id,
                number,
                actor_id,
                strategy,
                // What the person saw, when the request says it: a row still
                // lagging a push answers `409`, and so does a push that lands
                // from here on (card_9ff26bb95dc9, card_c9e98b4c8bf4). When it
                // does not, `merge_pr` reads the branch once and stays with it.
                seen_head.as_deref(),
                Some(&state.delivery_tracker),
                &state.storage_limits,
            )
            .await?;
            spawn_hooks_for_merge(&state, actor_id, result.base_ref_update.clone());
            let head_branch = if delete_head_branch {
                Some(delete_head_branch_of_merged(&state, pr, actor_id).await)
            } else {
                None
            };
            Ok((result, head_branch))
        })
        .await;

    match merged {
        Ok((result, head_branch)) => {
            let mut body = match serde_json::to_value(&result) {
                Ok(body) => body,
                Err(e) => return AppError::from(anyhow::Error::from(e)).into_response(),
            };
            if let (Some((deleted, kept)), Some(fields)) = (head_branch, body.as_object_mut()) {
                fields.insert("head_branch_deleted".into(), deleted.into());
                if let Some(kept) = kept {
                    fields.insert("head_branch_kept".into(), kept.into());
                }
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        // Every way a merge fails used to be the client's fault: a closed PR, a
        // draft, a racing attempt and a merge conflict all answered 400 — as did
        // a dead database and a failed git invocation, with the `db: ...`
        // context or the git command line in the body. The state outcomes now
        // carry `rg_core::error::Conflict` (409); everything else falls through
        // to the funnel, which classifies and sanitizes it.
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Delete the head branch of a pull request that has just been merged: whether
/// it went, and why it stayed.
///
/// The merge has landed whatever happens here: a branch that must stay is
/// reported beside the merge, never as its failure. A task of its own inside
/// the merge's, so that a panic is reported the same way.
async fn delete_head_branch_of_merged(
    state: &AppState,
    pr: rg_db::entities::pull_request::Model,
    actor_id: i64,
) -> (bool, Option<String>) {
    let owned_state = state.clone();
    let deleted = state
        .tracked_ref_operation(async move {
            let (head_repo_id, update) = rg_core::repo::refs::delete_merged_head_branch(
                &owned_state.db,
                &owned_state.repo_root,
                &pr,
                actor_id,
            )
            .await?;
            owned_state.spawn_post_push_hooks(
                head_repo_id,
                Some(actor_id),
                rg_core::push_hooks::PushOrigin::of_current_credential(),
                vec![update],
            );
            Ok(())
        })
        .await;
    match deleted {
        Ok(()) => (true, None),
        Err(e) => match rg_core::error::client_facing_message(&e) {
            Some(reason) => (false, Some(reason)),
            None => {
                tracing::error!(
                    error = %format!("{e:#}"),
                    "deleting a merged head branch failed"
                );
                (
                    false,
                    Some("the head branch could not be deleted".to_string()),
                )
            }
        },
    }
}

#[utoipa::path(
    put,
    path = "/repos/{owner}/{name}/pulls/{number}/auto-merge",
    tag = "Pull Requests",
    request_body(content = serde_json::Value,
        description = "`strategy` (`merge`, `squash` or `rebase`). Optional: `head_sha`, the full id of the head commit you have seen. Send it: if somebody pushes after you looked, the answer is `409` instead of a merge of commits nobody read. Without it the head at the time of the request is taken"),
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    responses(
        (status = 200, body = serde_json::Value),
        (status = 400, description = "Bad request, or `head_sha` is not a full commit id", body = serde_json::Value),
        (status = 403, body = serde_json::Value),
        (status = 409, description = "The pull request is closed or a draft, or its head is not `head_sha` any more (`error.reason` is `head_moved`)", body = serde_json::Value),
    )
)]
pub async fn enable_auto_merge(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repo_model,
        actor_id,
    }: RepoWrite,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    Json(req): Json<EnableAutoMergeRequest>,
) -> impl IntoResponse {
    let strategy = match rg_core::pull_request::MergeStrategy::parse(&req.strategy) {
        Ok(strategy) => strategy,
        Err(error) => return AppError::bad_request(error).into_response(),
    };
    // Auto-merge merges later, from a pipeline callback that carries no
    // credential: a token kept off protected branches has to be refused when
    // it *schedules* the merge, because nothing will ask it again
    // (card_60a80311d512).
    let pr = match rg_core::pull_request::get_pr(&state.db, repo_model.id, number).await {
        Ok(pr) => pr,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Err(error) = crate::agent_scope::confine_pull_request_head(
        grant.as_ref().map(|Extension(grant)| grant),
        &headers,
        &pr,
        "enable_auto_merge",
    )
    .await
    {
        return error.into_response();
    }
    if let Err(error) = rg_core::auth::credential_context::refuse_write_scoped_merge(
        &state.db,
        repo_model.id,
        "enable_auto_merge",
    )
    .await
    {
        return AppError::from(error).into_response();
    }
    if let Err(error) = rg_core::auth::credential_context::refuse_protected_write(
        &state.db,
        repo_model.id,
        &pr.base_branch,
    )
    .await
    {
        return AppError::from(error).into_response();
    }
    // Enabling and the merge it may make on the spot are one operation: cut
    // between the two, the pull request would wait for an event that has
    // already happened, and cut after the merge it would owe its hooks (F76).
    let operation_state = state.clone();
    let seen_head = req.head_sha;
    let evaluated = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            // A closed PR, a draft or a queue run in progress are typed
            // `Conflict` and answer 409; an unknown PR is 404; the update behind
            // them is ours.
            let enabled = rg_core::pull_request::enable_auto_merge(
                &state.db,
                &state.repo_root,
                repo_model.id,
                number,
                strategy,
                actor_id,
                seen_head.as_deref(),
            )
            .await?;
            match rg_core::pull_request::try_auto_merge(
                &state.db_pools(),
                &state.repo_root,
                repo_model.id,
                number,
                &state.storage_limits,
            )
            .await
            {
                Ok(outcome) => {
                    // Enabling auto-merge on a PR whose conditions are already
                    // met merges it right here, moving the base branch — same
                    // debt as the explicit merge above.
                    spawn_hooks_for_merge(
                        &state,
                        actor_id,
                        outcome
                            .merge
                            .as_ref()
                            .and_then(|merge| merge.base_ref_update.clone()),
                    );
                    Ok(outcome)
                }
                // `try_auto_merge` returns every *unsatisfied* condition as a
                // pending `Ok(outcome)`, so an `Err` here is only ever a git or
                // database failure — precisely the thing that must never be
                // reported as a bad request. A branch-protection rule the server
                // could not read is on this side of that line and not on the
                // pending one: the check never ran, so there is no condition to
                // wait for (card_af2abe7904bd).
                Err(error) => {
                    if let Err(clear_error) =
                        rg_db::ops::pull_request_ops::clear_auto_merge_attempt(&state.db, &enabled)
                            .await
                    {
                        tracing::error!(pr_id = enabled.id, %clear_error,
                            "failed to clear auto-merge after a rejected enable request");
                    }
                    Err(error)
                }
            }
        })
        .await;
    match evaluated {
        Ok(outcome) => (StatusCode::OK, Json(outcome)).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/{number}/auto-merge",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    responses((status = 200, body = serde_json::Value), (status = 403, body = serde_json::Value))
)]
pub async fn disable_auto_merge(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repository,
        actor_id,
    }: RepoWrite,
) -> impl IntoResponse {
    match rg_core::pull_request::disable_auto_merge(&state.db, repository.id, number, actor_id)
        .await
    {
        Ok(pr) => (StatusCode::OK, Json(pr)).into_response(),
        // Nothing here is the caller's to get wrong — the PR was resolved and the
        // write is unconditional — so an unknown PR is 404 and the rest is a 5xx.
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/ci-approval",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    request_body(content = serde_json::Value,
        description = "`{\"head_sha\": \"<full sha>\"}`: the head the approver reviewed"),
    responses(
        (status = 200, description = "CI approved for the PR's current head", body = serde_json::Value),
        (status = 400, description = "No `head_sha`, or the pull request has no head commit", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Write access or a human approver is required", body = serde_json::Value),
        (status = 409, description = "The pull request is not open, or its head is not the `head_sha` given any more (`error.reason` is `head_moved`)", body = serde_json::Value),
    ),
)]
/// POST /api/v1/repos/:owner/:name/pulls/:number/ci-approval
///
/// The maintainer action a fork PR waits for. A pipeline runs under the *base*
/// repository's id and is handed that repository's CI secrets, so an unreviewed
/// head must not start one on its own — and until this endpoint existed the
/// answer to that was that a fork PR got no CI at all (card_94834ecee708).
///
/// A human with `RepoWrite`, not the PR author: the whole point is that somebody
/// already trusted to write here has looked at the diff. The approval is recorded
/// against the head commit, so it does not survive the next push — and only if
/// that is the `head_sha` the body names, so a push that lands while the person
/// reads is not approved in place of what they read.
pub async fn approve_pr_ci(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repository,
        actor_id,
    }: RepoWrite,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    body: Option<Json<ApproveCiRequest>>,
) -> impl IntoResponse {
    if let Some(Extension(grant)) = grant
        .as_ref()
        .filter(|Extension(grant)| grant.owner().is_bot())
    {
        return grant
            .deny(
                &headers,
                "a person must approve fork pull request CI",
                serde_json::json!({
                    "reason": "human_approval_required",
                    "action": "fork_pr_ci",
                    "repo_id": repository.id,
                    "pr_number": number,
                }),
            )
            .await
            .into_response();
    }
    let pr = match rg_core::pull_request::get_pr(&state.db, repository.id, number).await {
        Ok(pr) => pr,
        Err(error) => return AppError::from(error).into_response(),
    };
    // Approving releases the head repository's code into this repository's
    // pipeline, whose logs and artifacts the token can then read.
    if let Err(error) = crate::agent_scope::confine_pull_request_head(
        grant.as_ref().map(|Extension(grant)| grant),
        &headers,
        &pr,
        "fork_pr_ci",
    )
    .await
    {
        return error.into_response();
    }
    let seen_head = body
        .as_ref()
        .and_then(|Json(body)| body.head_sha.as_deref());
    match rg_core::pull_request::approve_pull_request_ci(&state.db, &pr, actor_id, seen_head).await
    {
        Ok(approved) => {
            // Same shape as reopening a PR: the approval is what makes this head
            // eligible, so the run it unblocks starts from here rather than
            // waiting for the next push that nobody may ever make.
            state.spawn_pull_request_ci(approved.clone(), Some(actor_id));
            (StatusCode::OK, Json(approved)).into_response()
        }
        // A PR that is not open and a head that moved under the approver, or
        // is not the one they reviewed, are all `Conflict` → 409 — state the
        // caller can wait out; a PR with no head commit to approve and a request
        // that does not name one are `InvalidRequest` → 400; the reload behind
        // them is ours and stays a 5xx.
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/merge-queue",
    tag = "Pull Requests",
    params(("owner" = String, Path), ("name" = String, Path)),
    responses((status = 200, body = serde_json::Value))
)]
pub async fn list_merge_queue(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoRead { repo: repository }: RepoRead,
) -> impl IntoResponse {
    let entries = match rg_db::ops::merge_queue_ops::list_by_repo(&state.db, repository.id).await {
        Ok(entries) => entries,
        Err(error) => return AppError::from(error).into_response(),
    };
    let mut response = Vec::with_capacity(entries.len());
    let mut unchecked = std::collections::HashMap::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let pr = match rg_db::entities::pull_request::Entity::find_by_id(entry.pr_id)
            .one(&state.db)
            .await
        {
            Ok(Some(pr)) if pr.repo_id == repository.id => pr,
            Ok(_) => continue,
            Err(error) => return AppError::from(error).into_response(),
        };
        let checked = entry
            .merge_group_sha
            .unwrap_or_else(|| format!("refs/heads/{}", pr.base_branch));
        let no_pipeline = match unchecked.entry(checked) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(place) => {
                let why = why_no_merge_group(&state, &repository, &owner, place.key()).await;
                place.insert(why)
            }
        };
        response.push(MergeQueueEntryResponse {
            id: entry.id,
            position: index + 1,
            pr_id: entry.pr_id,
            pr_number: pr.number,
            title: pr.title,
            strategy: entry.strategy,
            status: entry.status,
            enqueued_by_id: entry.enqueued_by_id,
            created_at: entry.created_at,
            no_pipeline: no_pipeline.clone(),
        });
    }
    (StatusCode::OK, Json(response)).into_response()
}

/// Why the merge queue gets no pipeline for a merge, when no CI file at `revision`
/// names the event. The queue is shown without that when it cannot be told.
async fn why_no_merge_group(
    state: &AppState,
    repository: &rg_db::entities::repository::Model,
    owner: &str,
    revision: &str,
) -> Option<String> {
    let found = async {
        let namespace =
            crate::api::ci::resolve_repo_storage_owner(state, repository, owner).await?;
        let repo_path = state
            .repo_root
            .join(format!("{namespace}/{}.git", repository.name));
        let commit = crate::api::ci::resolve_commit_sha(&repo_path, revision);
        let Some(commit) = commit.await? else {
            return Ok(None);
        };
        let why = state
            .ci_engine
            .unnamed_event_async(&repo_path, &commit, "merge_group");
        Ok::<_, AppError>(why.await?)
    };
    match found.await {
        Ok(why) => why,
        Err(error) => {
            tracing::warn!(
                repo_id = repository.id,
                revision,
                error = %format!("{error:?}"),
                "it could not be read whether the merge queue gets a pipeline"
            );
            None
        }
    }
}

#[utoipa::path(
    put,
    path = "/repos/{owner}/{name}/pulls/{number}/merge-queue",
    tag = "Pull Requests",
    request_body(content = serde_json::Value,
        description = "`strategy` (`merge`, `squash` or `rebase`). Optional: `head_sha`, the full id of the head commit you have seen. Send it: if somebody pushes after you looked, the answer is `409` instead of a merge of commits nobody read. Without it the head at the time of the request is taken"),
    params(("owner" = String, Path), ("name" = String, Path), ("number" = i64, Path)),
    responses(
        (status = 200, description = "The pull request was enqueued. `entry` is its place in the queue after this pass: `queued`, `merged` or `failed`. `process.waiting_reason` says what the queue waits for", body = serde_json::Value),
        (status = 400, description = "Bad request, or `head_sha` is not a full commit id", body = serde_json::Value),
        (status = 403, body = serde_json::Value),
        (status = 404, description = "The pull request or repository disappeared while it was being enqueued", body = serde_json::Value),
        (status = 409, description = "The pull request is closed or a draft: state the caller can wait out, as on POST .../merge. Or its head is not `head_sha` any more (`error.reason` is `head_moved`)", body = serde_json::Value),
    )
)]
pub async fn enqueue_merge_queue(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repository,
        actor_id,
    }: RepoWrite,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    Json(req): Json<EnableAutoMergeRequest>,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, repository.id, number).await {
        Ok(pr) => pr,
        Err(error) => return AppError::from(error).into_response(),
    };
    if let Err(error) = crate::agent_scope::confine_pull_request_head(
        grant.as_ref().map(|Extension(grant)| grant),
        &headers,
        &pr,
        "enqueue_merge_queue",
    )
    .await
    {
        return error.into_response();
    }
    let strategy = match rg_core::pull_request::MergeStrategy::parse(&req.strategy) {
        Ok(strategy) => strategy,
        Err(error) => return AppError::bad_request(error).into_response(),
    };
    // The queue merges this entry on a later pass as readily as on this one, so
    // a token kept off protected branches is refused at the door
    // (card_60a80311d512).
    if let Err(error) = rg_core::auth::credential_context::refuse_write_scoped_merge(
        &state.db,
        repository.id,
        "enqueue_merge_queue",
    )
    .await
    {
        return AppError::from(error).into_response();
    }
    if let Err(error) = rg_core::auth::credential_context::refuse_protected_write(
        &state.db,
        repository.id,
        &pr.base_branch,
    )
    .await
    {
        return AppError::from(error).into_response();
    }
    // Enqueueing runs the queue, and a queue run merges, so the entry, the pass
    // and the hooks its merges owe are one operation (F76).
    let operation_state = state.clone();
    let seen_head = req.head_sha;
    let queued = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            let entry = rg_core::pull_request::merge_queue::enqueue(
                &state.db,
                &repository,
                &pr,
                actor_id,
                strategy,
                seen_head.as_deref(),
            )
            .await?;
            let rg_core::pull_request::merge_queue::MergeQueueRun {
                done: mut process,
                error,
            } = rg_core::pull_request::merge_queue::process_repository_with_ci(
                &state.db,
                &state.repo_root,
                &repository,
                &state.pipeline_ci(),
            )
            .await;
            // The branches the pass moved owe the hooks just like any other
            // merge does (card_73a1ec5b32f3).
            //
            // Whether or not the pass broke: one that failed on the third entry
            // still merged the first two, and those merges are on the base branch
            // (card_94dbd5fd4bce).
            state.spawn_merge_push_hooks(Some(actor_id), process.merged_ref_updates.clone());
            // The pull request is in the queue, which is what was asked for. What
            // broke the pass is most often another entry's, and is tried again.
            if let Some(error) = error {
                tracing::warn!(
                    repo_id = repository.id,
                    pr_id = pr.id,
                    error = %format!("{error:#}"),
                    "merge queue evaluation failed"
                );
                if !process.merged.contains(&pr.id) && !process.failed.contains(&pr.id) {
                    process.waiting_reason.get_or_insert_with(|| {
                        "the server could not process the merge queue; it tries again by itself"
                            .to_string()
                    });
                }
            }
            let entry = match rg_db::ops::merge_queue_ops::find_by_pr(&state.db, pr.id).await {
                Ok(current) => current.unwrap_or(entry),
                Err(error) => {
                    tracing::warn!(
                        pr_id = pr.id,
                        error = %format!("{error:#}"),
                        "could not read a merge queue entry again"
                    );
                    entry
                }
            };
            Ok((entry, process))
        })
        .await;
    match queued {
        Ok((entry, process)) => (
            StatusCode::OK,
            Json(serde_json::json!({"entry": entry, "process": process})),
        )
            .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/{number}/merge-queue",
    tag = "Pull Requests",
    params(("owner" = String, Path), ("name" = String, Path), ("number" = i64, Path)),
    responses(
        (status = 204),
        (status = 404, body = serde_json::Value),
        (status = 409, description = "The merge queue is already merging this pull request", body = serde_json::Value),
    )
)]
pub async fn cancel_merge_queue(
    State(state): State<AppState>,
    Path((_, _, number)): Path<(String, String, i64)>,
    RepoWrite {
        repo: repository,
        actor_id,
    }: RepoWrite,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, repository.id, number).await {
        Ok(pr) => pr,
        Err(error) => return AppError::from(error).into_response(),
    };
    match rg_core::pull_request::merge_queue::cancel(&state.db, &state.repo_root, &pr, actor_id)
        .await
    {
        Ok(CancelOutcome::Canceled) => {
            state.wake_merge_queue(repository).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(CancelOutcome::NotQueued) => {
            AppError::not_found("pull request is not queued").into_response()
        }
        // Not a 404: the entry is right there, a worker is merging it, and the
        // caller is simply too late. A 404 here reads as "you have the wrong
        // PR" and sends the client looking for a resource it already has.
        Ok(CancelOutcome::AlreadyMerging) => AppError::conflict(
            "the merge queue is already merging this pull request; it can no longer be canceled",
        )
        .into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[cfg(test)]
mod codeowners_diagnostic_logging_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn every_codeowners_diagnostic_reaches_the_operator_log() {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let diagnostics = [
            rg_core::review::codeowners::CodeownersDiagnostic {
                line: 4,
                declaration: "docs@example.com".into(),
                reason: "unsupported email owner".into(),
            },
            rg_core::review::codeowners::CodeownersDiagnostic {
                line: 7,
                declaration: "@missing".into(),
                reason: "account does not exist".into(),
            },
        ];

        log_codeowners_diagnostics(42, &diagnostics);

        let rendered = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert_eq!(
            rendered.matches("CODEOWNERS declaration ignored").count(),
            2
        );
        for expected in [
            "pr_id=42",
            "line=4",
            "declaration=docs@example.com",
            "reason=unsupported email owner",
            "line=7",
            "declaration=@missing",
            "reason=account does not exist",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in {rendered}"
            );
        }
    }

    #[test]
    fn create_pr_keeps_the_diagnostic_logger_wired() {
        let production = rust_source::production_rust_code_only(include_str!("pulls.rs"));

        assert!(
            production.contains("log_codeowners_diagnostics(pr.id, &outcome.diagnostics);"),
            "create_pr must surface successful CODEOWNERS diagnostics"
        );
    }
}

//! REST API handlers for PR code reviews.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use sea_orm::{EntityTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use utoipa::ToSchema;

use crate::agent_scope::TokenGrant;
use crate::api::repo_access::{self, RepoAuthRead, RepoRead, RepoWrite};
use crate::error::AppError;
use crate::AppState;
use rg_db::entities::{
    merge_queue_entry, pr_event, pr_review, pr_reviewer_request, pull_request, review_comment,
};
use rg_db::ops::comment_kind::CommentKind;

// ── Request / Response types ──────────────────────────────────────────

#[derive(Deserialize)]
pub struct SubmitReviewRequest {
    /// comment / approve / request_changes
    pub action: String,
    #[serde(default)]
    pub body: Option<String>,
    /// The commit the review is about: the current head without it. An approval
    /// of a commit that is not the head any more is refused.
    #[serde(default)]
    pub commit_id: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateReviewCommentRequest {
    #[serde(default)]
    pub review_id: Option<i64>,
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub start_side: Option<String>,
    pub body: String,
    #[serde(default)]
    pub suggestion: Option<String>,
    /// The commit whose diff was commented on. A `suggestion` replaces lines by
    /// their number in that commit's file, and is only a remark without it.
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub reply_to_id: Option<i64>,
}

#[derive(Deserialize)]
pub struct RequestReviewerRequest {
    pub username: String,
}

#[derive(Serialize)]
pub struct RequestedReviewerResponse {
    pub id: i64,
    pub reviewer_id: i64,
    pub username: String,
    pub requested_by_id: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize)]
pub struct SetThreadResolutionRequest {
    pub resolved: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct ApplySuggestionsRequest {
    pub comment_ids: Vec<i64>,
}

#[derive(Serialize)]
pub struct TimelineActor {
    pub id: i64,
    pub username: String,
    /// When the actor is a bot, the person it acts for — so an agent's approval
    /// or applied suggestion does not read as its owner's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_owner: Option<String>,
}

#[derive(Serialize)]
pub struct ReviewTimelineEvent {
    pub id: String,
    pub kind: String,
    pub actor: Option<TimelineActor>,
    /// Who wrote this on the platform it was imported from, beside the local
    /// `actor` that ran the import (card_04088376105b). On the event rather
    /// than the actor: the byline outlives the local account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_author: Option<OriginalAuthor>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub body: Option<String>,
    pub metadata: serde_json::Value,
}

/// The source platform's login for something an import brought, and the
/// platform it is a login on.
#[derive(Serialize)]
pub struct OriginalAuthor {
    pub login: String,
    pub service: String,
}

impl OriginalAuthor {
    fn of(login: &Option<String>, service: &Option<String>) -> Option<Self> {
        Some(Self {
            login: login.clone()?,
            service: service.clone()?,
        })
    }
}

/// The read gate itself is stated in the handler signature (`RepoAuthRead`);
/// what is left here is the part a type cannot express — the caller must also
/// be the pull request's author or a writer on the repository.
async fn require_pr_manager(
    state: &AppState,
    repo_model: rg_db::entities::repository::Model,
    actor_id: i64,
    owner: &str,
    repo: &str,
    number: i64,
) -> Result<
    (
        rg_db::entities::repository::Model,
        i64,
        rg_db::entities::pull_request::Model,
    ),
    AppError,
> {
    let pr = rg_core::pull_request::get_pr(&state.db, owner, repo, number)
        .await
        .map_err(AppError::from)?;
    // A permission check that failed is not a permission check that said "no":
    // `unwrap_or(false)` handed a repository writer a 403 whenever the query
    // behind it broke, hiding our outage behind the caller's credentials.
    let can_write = match repo_access::may_write(state, &repo_model, Some(actor_id)).await {
        Ok(allowed) => allowed,
        Err(error) => return Err(error),
    };
    if pr.author_id != actor_id && !can_write {
        return Err(AppError::forbidden(
            "only the PR author or a repository writer may manage reviewers",
        ));
    }
    Ok((repo_model, actor_id, pr))
}

/// Fetch a review and re-anchor it to the pull request the caller was
/// authorized for.
///
/// A review id is a global `pr_reviews` primary key while the gate above it
/// only proves something about `{owner}/{name}`, and the route's `{number}`
/// only names a pull request *within* that repository — so both halves have to
/// be re-checked: the review must belong to this repository **and** to this
/// pull request. Anchoring to the repository alone would still let a review on
/// PR #7 be dismissed through the URL of PR #9.
///
/// A mismatch answers 404 rather than 403: a 403 would still confirm the id
/// exists, which is most of what an id-walking caller wants to learn.
///
/// `get_review`, `dismiss_review` and `create_review_comment` each spelled the
/// two-part comparison inline — and the third takes its id from the request
/// *body*, where no path parameter announces it. A named helper is the form
/// `global_id_anchor_guard` can read; a comparison is not.
async fn review_in_pr(
    state: &AppState,
    repo_id: i64,
    pr_id: i64,
    review_id: i64,
) -> Result<rg_db::entities::pr_review::Model, AppError> {
    match rg_core::review::service::get_review(&state.db, review_id).await {
        Ok(review) if review.repo_id == repo_id && review.pr_id == pr_id => Ok(review),
        Ok(_) => Err(AppError::not_found("review not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

/// A review comment as a reader is shown it: the row, who wrote it and — for a
/// bot — on whose behalf.
///
/// The rows used to go out bare, with only `author_id`, so an inline thread
/// could not say that the reply "Applied in the latest commit" came from an
/// agent rather than from the person it acts for (card_691280137be7).
#[derive(Serialize)]
pub struct ReviewCommentResponse {
    #[serde(flatten)]
    pub comment: review_comment::Model,
    pub author: Option<String>,
    /// When the author is a bot, the person it acts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_bot_owner: Option<String>,
    /// The comment on its pull request's page, when `external_url` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    /// The files uploaded into the comment, as its `/assets` lists them.
    pub attachments: Vec<crate::api::attachments::AttachmentResponse>,
    /// Who reacted to it, summed up for the caller.
    pub reactions: Vec<crate::api::reactions::ReactionSummary>,
}

/// `comments` as every answer that carries them shows them: with their authors,
/// their links, the files uploaded into them and the reactions to them, `reader`
/// being told their own. What it asks of the database does not grow with the
/// number of comments.
async fn review_comment_responses(
    state: &AppState,
    owner: &str,
    repo: &str,
    repo_id: i64,
    number: i64,
    comments: Vec<review_comment::Model>,
    reader: Option<i64>,
) -> Result<Vec<ReviewCommentResponse>, AppError> {
    let links = crate::html_url::Links::new(state, owner, repo);
    let mut names = super::author_names::AuthorNames::default();
    names
        .prefetch(&state.db, comments.iter().map(|comment| comment.author_id))
        .await?;
    let ids: Vec<i64> = comments.iter().map(|comment| comment.id).collect();
    let mut attachments = crate::api::attachments::of_comments(
        &state.db,
        owner,
        repo,
        repo_id,
        CommentKind::Review,
        &ids,
    )
    .await?;
    let mut reactions =
        crate::api::reactions::of_comments(&state.db, CommentKind::Review, &ids, reader).await?;
    let mut responses = Vec::with_capacity(comments.len());
    for comment in comments {
        let (author, author_bot_owner) = names.author(&state.db, comment.author_id).await?;
        responses.push(ReviewCommentResponse {
            reactions: reactions.remove(&comment.id).unwrap_or_default(),
            html_url: links.review_comment(number, comment.id),
            attachments: attachments.remove(&comment.id).unwrap_or_default(),
            comment,
            author,
            author_bot_owner,
        });
    }
    Ok(responses)
}

/// One comment; see [`review_comment_responses`].
async fn review_comment_response(
    state: &AppState,
    owner: &str,
    repo: &str,
    repo_id: i64,
    number: i64,
    comment: review_comment::Model,
    actor_id: i64,
) -> axum::response::Response {
    match review_comment_responses(
        state,
        owner,
        repo,
        repo_id,
        number,
        vec![comment],
        Some(actor_id),
    )
    .await
    {
        Ok(mut responses) => Json(responses.remove(0)).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The applied suggestions with their authors, in the shape
/// [`rg_core::review::service::AppliedSuggestions`] has.
async fn applied_suggestions_response(
    state: &AppState,
    owner: &str,
    repo: &str,
    repo_id: i64,
    number: i64,
    applied: rg_core::review::service::AppliedSuggestions,
    actor_id: i64,
) -> axum::response::Response {
    let rg_core::review::service::AppliedSuggestions {
        comments,
        commit_sha,
    } = applied;
    match review_comment_responses(
        state,
        owner,
        repo,
        repo_id,
        number,
        comments,
        Some(actor_id),
    )
    .await
    {
        Ok(comments) => (
            StatusCode::OK,
            Json(serde_json::json!({ "comments": comments, "commit_sha": commit_sha })),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

/// The review comment `comment_id`, if it is on pull request `number` of
/// `repo_id` — the anchor the moderation routes call before anything else. The
/// moderation service checks the same pairing again; this is the half the
/// global-id guard can read in the handler.
async fn review_comment_in_pr(
    state: &AppState,
    repo_id: i64,
    number: i64,
    comment_id: i64,
) -> Result<rg_db::entities::review_comment::Model, AppError> {
    let comment = rg_db::ops::review_comment_ops::find_by_id(&state.db, comment_id)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::not_found("comment not found"))?;
    match rg_db::ops::pull_request_ops::find_by_id(&state.db, comment.pr_id).await {
        Ok(Some(pr)) if pr.repo_id == repo_id && pr.number == number => Ok(comment),
        Ok(_) => Err(AppError::not_found("comment not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

/// As with [`require_pr_manager`], authentication and repository read access
/// are already proven by the handler's `RepoAuthRead`; this resolves the
/// suggestion's source and checks write access on the *head* repository.
async fn require_suggestion_source(
    state: &AppState,
    actor_id: i64,
    owner: &str,
    repo: &str,
    number: i64,
    headers: &HeaderMap,
    grant: Option<&TokenGrant>,
) -> Result<
    (
        i64,
        rg_db::entities::user::Model,
        rg_db::entities::pull_request::Model,
        rg_db::entities::repository::Model,
        String,
    ),
    AppError,
> {
    let pr = rg_core::pull_request::get_pr(&state.db, owner, repo, number)
        .await
        .map_err(AppError::from)?;
    if pr.state != "open" {
        return Err(AppError::conflict("pull request is not open"));
    }
    crate::agent_scope::confine_pull_request_head(grant, headers, &pr, "apply_review_suggestion")
        .await?;
    let source_repo_id = pr.head_repo_id.unwrap_or(pr.repo_id);
    let source_repo = rg_db::entities::repository::Entity::find_by_id(source_repo_id)
        .one(&state.db)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::not_found("source repository not found"))?;
    let can_write = match repo_access::may_write(state, &source_repo, Some(actor_id)).await {
        Ok(allowed) => allowed,
        Err(error) => return Err(error),
    };
    if !can_write {
        return Err(AppError::forbidden(
            "write access to the PR source repository is required",
        ));
    }
    let actor = rg_db::ops::user_ops::find_by_id(&state.db, actor_id)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::unauthorized("user not found"))?;
    let source_namespace = if let Some(org_id) = source_repo.org_id {
        rg_db::ops::org_ops::get_org(&state.db, org_id)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::not_found("source repository organization not found"))?
            .name
    } else {
        rg_db::ops::user_ops::find_by_id(&state.db, source_repo.owner_id)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::not_found("source repository owner not found"))?
            .username
    };
    Ok((actor_id, actor, pr, source_repo, source_namespace))
}

/// Hand a suggestion commit to the same post-push automation a `git push` gets.
///
/// Applying a suggestion writes a real commit onto the PR's head branch
/// (`rg_core::review::service` clones the bare repo, commits and pushes back),
/// so everything a push owes is owed here too: CI, the `push` webhook, the
/// real-time and watch fan-outs, and the auto-merge / merge-queue evaluation a
/// new head can unblock. This used to be a hand-written partial copy of the hook
/// run — a CI trigger plus the merge evaluation, nothing else, both awaited
/// inside the request instead of detached through `delivery_tracker()`
/// (card_e324a9281789).
///
/// The CI event name changes with the move, `suggestion` → `push`, and that is a
/// repair rather than a loss: `Workflow::matches_event` knows only `push`,
/// `pull_request` and `merge_group`, so a repository whose CI lives in
/// `.gitea/workflows/` matched *no* workflow for `suggestion` and got a log line
/// where it expected a pipeline. The actor is not lost with it — it rides along
/// as the hook run's `pusher_id`, which is what the pipeline records as
/// `triggered_by`.
fn after_suggestions_applied(
    state: &AppState,
    actor_id: i64,
    pr: &rg_db::entities::pull_request::Model,
    source_repo: &rg_db::entities::repository::Model,
    source_namespace: &str,
    commit_sha: &str,
) {
    // `apply_suggestions` refuses a PR without a head SHA and always writes a
    // fresh commit, so neither guard should ever fire. They are here because the
    // failure mode is silent and wrong rather than loud: an all-zero `old_sha`
    // reads as a *created* branch and an unchanged pair as a no-op push, so a
    // bad ref update would fire `branch.created` for a branch that has existed
    // for months.
    let old_sha = match pr.head_sha.as_deref() {
        Some(old_sha) if !old_sha.is_empty() && old_sha != commit_sha => old_sha,
        _ => {
            tracing::warn!(
                pr_id = pr.id,
                head_sha = ?pr.head_sha,
                commit_sha,
                "suggestion commit has no usable previous head — skipping post-push hooks \
                 rather than reporting a bogus ref update"
            );
            return;
        }
    };

    state.spawn_post_push_hooks(
        state
            .repo_root
            .join(format!("{source_namespace}/{}.git", source_repo.name)),
        source_namespace.to_string(),
        source_repo.name.clone(),
        Some(actor_id),
        // Inside the request that applied the suggestion: an agent run's
        // suggestion commit starts no pipeline by itself (ADR-0001 D4).
        rg_core::push_hooks::PushOrigin::of_current_credential(),
        vec![rg_git::protocol::receive_pack::RefUpdate {
            old_sha: old_sha.to_string(),
            new_sha: commit_sha.to_string(),
            refname: format!("refs/heads/{}", pr.head_branch),
            status: "ok".to_string(),
            message: String::new(),
        }],
    );
}

// ── Review handlers ───────────────────────────────────────────────────

/// List reviews for a PR.
/// GET /api/v1/repos/:owner/:name/pulls/:number/reviews
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/reviews",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_reviews(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { .. }: RepoRead,
) -> impl IntoResponse {
    match rg_core::review::service::list_reviews(&state.db, &owner, &repo, number).await {
        Ok(reviews) => (StatusCode::OK, Json(reviews)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// The commit a request says it is about, once it is known to be one of `pr`
/// and is kept for it. Tracked: it may write a ref, and a client that hangs up
/// must not cut that off halfway.
async fn commit_of_pull_request(
    state: &AppState,
    pr: &rg_db::entities::pull_request::Model,
    commit_id: Option<String>,
) -> anyhow::Result<Option<rg_core::pull_request::held_commits::HeldCommit>> {
    let Some(sha) = commit_id else {
        return Ok(None);
    };
    let (owned_state, pr) = (state.clone(), pr.clone());
    state
        .tracked_ref_operation(async move {
            rg_core::pull_request::held_commits::HeldCommit::of(
                &owned_state.db,
                &owned_state.repo_root,
                &pr,
                &sha,
            )
            .await
            .map(Some)
        })
        .await
}

/// Submit a review on a PR.
/// POST /api/v1/repos/:owner/:name/pulls/:number/reviews
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/reviews",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value,
        description = "`action` (`comment`, `approve` or `request_changes`), optional `body`, and optional `commit_id`: the full id of the commit reviewed. Send it with `approve`: if somebody pushes after you looked, the answer is `409` instead of an approval of commits nobody read. Without it the review is about the head at the time of the request"),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request, or `commit_id` is not the full id of a commit of the pull request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 409, description = "The pull request is not open, or the head of it is not the `commit_id` of the approval any more (`error.reason` is `head_moved`)", body = serde_json::Value),
    ),
)]
pub async fn submit_review(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(req): Json<SubmitReviewRequest>,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };

    let action = match rg_core::review::service::ReviewAction::parse_action(&req.action) {
        Ok(a) => a,
        Err(e) => return AppError::from(e).into_response(),
    };
    if matches!(action.as_str(), "approve" | "request_changes") && pr.author_id == user_id {
        return AppError::bad_request(
            "a PR author cannot approve or request changes on their own PR",
        )
        .into_response();
    }
    let should_attempt_auto_merge = action.as_str() == "approve";
    let commit_id = match commit_of_pull_request(&state, &pr, req.commit_id).await {
        Ok(commit_id) => commit_id,
        Err(e) => return AppError::from(e).into_response(),
    };

    // One operation from the review to the last thing it owes. An approval may be
    // what a merge waited for, and then the base branch moves in here, on a thread
    // nothing can cancel: a reviewer who closes the page must not take the hooks of
    // that merge along (card_5c8c3448232a).
    let operation_state = state.clone();
    let body = req.body;
    let submitted = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            let review = rg_core::review::service::submit_review(
                &state.db_pools(),
                repo_model.id,
                number,
                user_id,
                action,
                body,
                commit_id,
            )
            .await?;
            if should_attempt_auto_merge {
                merge_what_the_approval_allowed(&state, &owner, &repo, &repo_model, &pr, user_id)
                    .await;
            }
            if let Some(body) = review.body.as_deref() {
                start_iteration_on_mention(
                    &state,
                    pr.id,
                    user_id,
                    body,
                    &format!("review:{}", review.id),
                )
                .await;
            }
            Ok(review)
        })
        .await;

    match submitted {
        Ok(review) => (StatusCode::CREATED, Json(review)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// An approval is the last condition an auto-merge or a queued PR was waiting
/// on, so this is a merge path like any other: the base branch it moves owes the
/// post-push hooks, and until card_73a1ec5b32f3 both ref moves here were dropped.
///
/// The approval itself stands whatever happens here, so a failure is logged and
/// not returned.
async fn merge_what_the_approval_allowed(
    state: &AppState,
    owner: &str,
    repo: &str,
    repo_model: &rg_db::entities::repository::Model,
    pr: &rg_db::entities::pull_request::Model,
    user_id: i64,
) {
    let mut merged = Vec::new();
    match rg_core::pull_request::try_auto_merge(
        &state.db_pools(),
        &state.repo_root,
        owner,
        repo,
        pr.number,
        &state.storage_limits,
    )
    .await
    {
        Ok(outcome) => {
            tracing::info!(pr_id = pr.id, status = %outcome.status, "auto-merge evaluated after approval");
            merged.extend(outcome.merge.and_then(|merge| merge.base_ref_update));
        }
        Err(error) => {
            tracing::warn!(
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "auto-merge attempt after approval failed"
            )
        }
    }
    let queue_run = rg_core::pull_request::merge_queue::process_repository_with_ci(
        &state.db,
        &state.repo_root,
        repo_model,
        &state.pipeline_ci(),
    )
    .await;
    // A pass that stopped part-way still merged everything ahead of the
    // failure. Those ref moves are taken first, so a failure on a later entry no
    // longer silently costs the earlier merges their hooks (card_94dbd5fd4bce).
    merged.extend(queue_run.done.merged_ref_updates);
    if let Some(error) = queue_run.error {
        tracing::warn!(
            repo_id = repo_model.id,
            error = %format!("{error:#}"),
            "merge queue evaluation after approval failed"
        );
    }
    state.spawn_merge_push_hooks(Some(user_id), merged);
}

/// A review or a line comment that mentions the bot of the pull request may
/// start the bot's next round on its branch (ADR-0001 D11,
/// card_5123a85574c3). Every check is the core's; nothing here changes the
/// answer to the request, which has already committed.
async fn start_iteration_on_mention(
    state: &AppState,
    pull_request_id: i64,
    author_id: i64,
    text: &str,
    source: &str,
) {
    rg_core::agent::iteration::after_review_mention(
        &state.db_pools(),
        &state.agent_run_launcher(),
        rg_core::agent::iteration::ReviewMention {
            pull_request_id,
            author_id,
            text,
            source,
        },
    )
    .await;
}

/// Get a single review.
/// GET /api/v1/repos/:owner/:name/pulls/:number/reviews/:id
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/reviews/{id}",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
        ("id" = i64, Path, description = "id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_review(
    State(state): State<AppState>,
    Path((owner, repo, number, id)): Path<(String, String, i64, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    match review_in_pr(&state, repo_model.id, pr.id, id).await {
        Ok(review) => (StatusCode::OK, Json(review)).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Dismiss a review.
/// POST /api/v1/repos/:owner/:name/pulls/:number/reviews/:id/dismiss
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/reviews/{id}/dismiss",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
        ("id" = i64, Path, description = "id"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn dismiss_review(
    State(state): State<AppState>,
    Path((owner, repo, number, id)): Path<(String, String, i64, i64)>,
    RepoWrite {
        repo: repo_model,
        actor_id: user_id,
    }: RepoWrite,
    Json(req): Json<DismissReviewRequest>,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    let review = match review_in_pr(&state, repo_model.id, pr.id, id).await {
        Ok(review) => review,
        Err(e) => return e.into_response(),
    };

    match rg_core::review::service::dismiss_review(&state.db, review.id, user_id, req.message).await
    {
        Ok(review) => (StatusCode::OK, Json(review)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Review comment handlers ───────────────────────────────────────────

/// List review comments for a PR.
/// GET /api/v1/repos/:owner/:name/pulls/:number/comments
#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/comments",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_review_comments(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { repo: repo_model }: RepoRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    let reader = crate::api::auth::extract_user_id(&headers, &state.jwt_secret);
    match rg_core::review::service::list_review_comments(&state.db, &owner, &repo, number).await {
        Ok(comments) => {
            match review_comment_responses(
                &state,
                &owner,
                &repo,
                repo_model.id,
                number,
                comments,
                reader,
            )
            .await
            {
                Ok(comments) => (StatusCode::OK, Json(comments)).into_response(),
                Err(error) => error.into_response(),
            }
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/timeline",
    tag = "Reviews",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    responses((status = 200, body = serde_json::Value))
)]
pub async fn get_review_timeline(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { .. }: RepoRead,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(error) => return AppError::from(error).into_response(),
    };
    let data = match load_timeline_data(&state.db, pr).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let timeline = build_review_timeline(data);
    (StatusCode::OK, Json(timeline)).into_response()
}

/// Everything the review timeline is assembled from, fetched up front.
struct TimelineData {
    pr: pull_request::Model,
    persisted_events: Vec<(pr_event::Model, serde_json::Value)>,
    reviews: Vec<pr_review::Model>,
    comments: Vec<review_comment::Model>,
    reviewer_requests: Vec<pr_reviewer_request::Model>,
    queue_entry: Option<merge_queue_entry::Model>,
    users: HashMap<i64, (String, Option<String>)>,
}

/// Load every source the timeline draws from for one PR. Any DB error is mapped
/// to the same `Response` the handler would have returned inline.
async fn load_timeline_data(
    db: &sea_orm::DatabaseConnection,
    pr: pull_request::Model,
) -> Result<TimelineData, axum::response::Response> {
    let stored_events = rg_db::ops::pr_event_ops::list_by_pr(db, pr.id)
        .await
        .map_err(|error| AppError::from(error).into_response())?;
    // `{}` used to stand in for metadata that would not decode, and it is not a
    // neutral placeholder here. The entry renders empty but real, and — worse —
    // `has_resource_event` deduplicates a stored event against the synthesized
    // one *by a field inside metadata*, so an empty object matches nothing and
    // the same event lands in the timeline twice: once hollow, once
    // synthesized. One unreadable blob thus became a visibly
    // self-contradicting history, served under `200`.
    let mut persisted_events = Vec::with_capacity(stored_events.len());
    for event in stored_events {
        let metadata: serde_json::Value = match serde_json::from_str(&event.metadata) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::error!(
                    pr_id = pr.id,
                    event_id = event.id,
                    error = %error,
                    "stored pr_events.metadata is not valid JSON"
                );
                return Err(
                    AppError::internal("stored pull request event is unreadable").into_response(),
                );
            }
        };
        persisted_events.push((event, metadata));
    }
    let reviews = rg_db::ops::pr_review_ops::list_by_pr(db, pr.id)
        .await
        .map_err(|error| AppError::from(error).into_response())?;
    let comments = rg_db::ops::review_comment_ops::list_by_pr(db, pr.id)
        .await
        .map_err(|error| AppError::from(error).into_response())?;
    let reviewer_requests = rg_db::ops::pr_reviewer_request_ops::list_by_pr(db, pr.id)
        .await
        .map_err(|error| AppError::from(error).into_response())?;
    let queue_entry = rg_db::ops::merge_queue_ops::find_by_pr(db, pr.id)
        .await
        .map_err(|error| AppError::from(error).into_response())?;

    let actor_ids = collect_timeline_actor_ids(
        &pr,
        &persisted_events,
        &reviews,
        &comments,
        &reviewer_requests,
        &queue_entry,
    );
    let mut names = super::author_names::AuthorNames::default();
    names
        .prefetch(db, actor_ids.iter().copied())
        .await
        .map_err(IntoResponse::into_response)?;
    let mut users = HashMap::with_capacity(actor_ids.len());
    for id in actor_ids {
        if let (Some(username), bot_owner) = names
            .author(db, id)
            .await
            .map_err(IntoResponse::into_response)?
        {
            users.insert(id, (username, bot_owner));
        }
    }

    Ok(TimelineData {
        pr,
        persisted_events,
        reviews,
        comments,
        reviewer_requests,
        queue_entry,
        users,
    })
}

/// Gather every user id referenced anywhere in the timeline so their usernames
/// can be resolved in a single query.
fn collect_timeline_actor_ids(
    pr: &pull_request::Model,
    persisted_events: &[(pr_event::Model, serde_json::Value)],
    reviews: &[pr_review::Model],
    comments: &[review_comment::Model],
    reviewer_requests: &[pr_reviewer_request::Model],
    queue_entry: &Option<merge_queue_entry::Model>,
) -> HashSet<i64> {
    let mut actor_ids = HashSet::from([pr.author_id]);
    actor_ids.extend(
        persisted_events
            .iter()
            .filter_map(|(event, _)| event.actor_id),
    );
    actor_ids.extend(reviews.iter().map(|review| review.reviewer_id));
    for comment in comments {
        actor_ids.insert(comment.author_id);
        actor_ids.extend(comment.suggestion_applied_by_id);
        actor_ids.extend(comment.resolved_by_id);
    }
    for request in reviewer_requests {
        actor_ids.insert(request.reviewer_id);
        actor_ids.insert(request.requested_by_id);
    }
    actor_ids.extend(pr.auto_merge_enabled_by_id);
    if let Some(entry) = queue_entry {
        actor_ids.insert(entry.enqueued_by_id);
    }
    actor_ids
}

/// Assemble the ordered timeline from the pre-loaded data.
fn build_review_timeline(data: TimelineData) -> Vec<ReviewTimelineEvent> {
    let TimelineData {
        pr,
        persisted_events,
        reviews,
        comments,
        reviewer_requests,
        queue_entry,
        users,
    } = data;
    // An imported comment on a diff line is written by whoever wrote the
    // review it sits under, so it carries that review's byline.
    let review_bylines = reviews
        .iter()
        .filter_map(|review| {
            Some((
                review.id,
                (
                    review.original_author.clone()?,
                    review.original_service.clone()?,
                ),
            ))
        })
        .collect();
    let mut builder = TimelineBuilder {
        persisted_events,
        users,
        review_bylines,
        timeline: Vec::new(),
    };
    builder.push_opened(&pr);
    builder.push_reviews(reviews);
    builder.push_comments(comments);
    builder.push_reviewer_requests(reviewer_requests);
    builder.push_lifecycle(&pr, queue_entry);
    builder.finish()
}

/// Accumulates synthetic + persisted timeline events, sharing the actor lookup
/// and "was this already persisted?" checks across all event sources.
struct TimelineBuilder {
    persisted_events: Vec<(pr_event::Model, serde_json::Value)>,
    users: HashMap<i64, (String, Option<String>)>,
    /// Source login and platform of each imported review, by review id.
    review_bylines: HashMap<i64, (String, String)>,
    timeline: Vec<ReviewTimelineEvent>,
}

impl TimelineBuilder {
    fn actor(&self, id: i64) -> Option<TimelineActor> {
        self.users
            .get(&id)
            .map(|(username, bot_owner)| TimelineActor {
                id,
                username: username.clone(),
                bot_owner: bot_owner.clone(),
            })
    }

    fn has_event(&self, kind: &str) -> bool {
        self.persisted_events
            .iter()
            .any(|(event, _)| event.event_type == kind)
    }

    fn has_resource_event(&self, kind: &str, field: &str, id: i64) -> bool {
        self.persisted_events.iter().any(|(event, metadata)| {
            event.event_type == kind
                && metadata.get(field).and_then(|value| value.as_i64()) == Some(id)
        })
    }

    fn push_opened(&mut self, pr: &pull_request::Model) {
        if self.has_event("pull_request_opened") {
            return;
        }
        let actor = self.actor(pr.author_id);
        self.timeline.push(ReviewTimelineEvent {
            id: format!("pr:{}:opened", pr.id),
            kind: "pull_request_opened".to_string(),
            actor,
            original_author: OriginalAuthor::of(&pr.original_author, &pr.original_service),
            created_at: pr.created_at,
            body: pr.body.clone(),
            metadata: serde_json::json!({"title": pr.title, "head_sha": pr.head_sha}),
        });
    }

    fn push_reviews(&mut self, reviews: Vec<pr_review::Model>) {
        for review in reviews {
            let kind = format!("review_{}", review.action);
            if self.has_resource_event(&kind, "review_id", review.id) {
                continue;
            }
            let actor = self.actor(review.reviewer_id);
            self.timeline.push(ReviewTimelineEvent {
                id: format!("review:{}", review.id),
                kind,
                actor,
                original_author: OriginalAuthor::of(
                    &review.original_author,
                    &review.original_service,
                ),
                created_at: review.created_at,
                body: review.body,
                metadata: serde_json::json!({"commit_id": review.commit_id}),
            });
        }
    }

    fn push_comments(&mut self, comments: Vec<review_comment::Model>) {
        for comment in comments {
            let comment_kind = if comment.reply_to_id.is_some() {
                "review_reply"
            } else if comment.suggestion.is_some() {
                "code_suggestion"
            } else {
                "review_comment"
            };
            if !self.has_resource_event(comment_kind, "comment_id", comment.id) {
                let actor = self.actor(comment.author_id);
                let original_author =
                    self.review_bylines
                        .get(&comment.review_id)
                        .map(|(login, service)| OriginalAuthor {
                            login: login.clone(),
                            service: service.clone(),
                        });
                self.timeline.push(ReviewTimelineEvent {
                    id: format!("comment:{}", comment.id),
                    kind: comment_kind.to_string(),
                    actor,
                    original_author,
                    created_at: comment.created_at,
                    body: Some(comment.body.clone()),
                    metadata: serde_json::json!({
                        "comment_id": comment.id,
                        "path": comment.path,
                        "start_line": comment.start_line,
                        "line": comment.line,
                        "side": comment.side,
                        "reply_to_id": comment.reply_to_id
                    }),
                });
            }
            if let (Some(applied_at), Some(applied_by_id)) = (
                comment.suggestion_applied_at,
                comment.suggestion_applied_by_id,
            ) {
                if !self.has_resource_event("suggestion_applied", "comment_id", comment.id) {
                    let actor = self.actor(applied_by_id);
                    self.timeline.push(ReviewTimelineEvent {
                        id: format!("comment:{}:applied", comment.id),
                        kind: "suggestion_applied".to_string(),
                        actor,
                        original_author: None,
                        created_at: applied_at,
                        body: None,
                        metadata: serde_json::json!({
                            "comment_id": comment.id,
                            "commit_sha": comment.suggestion_commit_sha
                        }),
                    });
                }
            }
            if let (Some(resolved_at), Some(resolved_by_id)) =
                (comment.resolved_at, comment.resolved_by_id)
            {
                if !self.has_resource_event("thread_resolved", "comment_id", comment.id) {
                    let actor = self.actor(resolved_by_id);
                    self.timeline.push(ReviewTimelineEvent {
                        id: format!("comment:{}:resolved", comment.id),
                        kind: "thread_resolved".to_string(),
                        actor,
                        original_author: None,
                        created_at: resolved_at,
                        body: None,
                        metadata: serde_json::json!({"comment_id": comment.id}),
                    });
                }
            }
        }
    }

    fn push_reviewer_requests(&mut self, reviewer_requests: Vec<pr_reviewer_request::Model>) {
        for request in reviewer_requests {
            if self.has_resource_event("reviewer_requested", "request_id", request.id) {
                continue;
            }
            let actor = self.actor(request.requested_by_id);
            let reviewer = self.users.get(&request.reviewer_id).cloned();
            self.timeline.push(ReviewTimelineEvent {
                id: format!("reviewer-request:{}", request.id),
                kind: "reviewer_requested".to_string(),
                actor,
                original_author: None,
                created_at: request.created_at,
                body: None,
                metadata: serde_json::json!({
                    "reviewer_id": request.reviewer_id,
                    "reviewer": reviewer
                }),
            });
        }
    }

    fn push_lifecycle(
        &mut self,
        pr: &pull_request::Model,
        queue_entry: Option<merge_queue_entry::Model>,
    ) {
        if let (Some(enabled_at), Some(enabled_by_id)) =
            (pr.auto_merge_enabled_at, pr.auto_merge_enabled_by_id)
        {
            if !self.has_event("auto_merge_enabled") {
                let actor = self.actor(enabled_by_id);
                self.timeline.push(ReviewTimelineEvent {
                    id: format!("pr:{}:auto-merge", pr.id),
                    kind: "auto_merge_enabled".to_string(),
                    actor,
                    original_author: None,
                    created_at: enabled_at,
                    body: None,
                    metadata: serde_json::json!({"strategy": pr.auto_merge_strategy}),
                });
            }
        }
        if let Some(entry) = queue_entry {
            if !self.has_resource_event("merge_queue_enqueued", "entry_id", entry.id) {
                let actor = self.actor(entry.enqueued_by_id);
                self.timeline.push(ReviewTimelineEvent {
                    id: format!("queue:{}:enqueued", entry.id),
                    kind: "merge_queue_enqueued".to_string(),
                    actor,
                    original_author: None,
                    created_at: entry.created_at,
                    body: None,
                    metadata: serde_json::json!({"strategy": entry.strategy}),
                });
            }
            if let Some(finished_at) = entry.finished_at {
                let kind = format!("merge_queue_{}", entry.status);
                if !self.has_resource_event(&kind, "entry_id", entry.id) {
                    self.timeline.push(ReviewTimelineEvent {
                        id: format!("queue:{}:{}", entry.id, entry.status),
                        kind,
                        actor: None,
                        original_author: None,
                        created_at: finished_at,
                        body: entry.failure_reason,
                        metadata: serde_json::json!({}),
                    });
                }
            }
        }
        if let Some(closed_at) = pr.closed_at {
            let kind = if pr.state == "merged" {
                "pull_request_merged"
            } else {
                "pull_request_closed"
            };
            if !self.has_event(kind) {
                self.timeline.push(ReviewTimelineEvent {
                    id: format!("pr:{}:{}", pr.id, pr.state),
                    kind: kind.to_string(),
                    actor: None,
                    original_author: None,
                    created_at: closed_at,
                    body: None,
                    metadata: serde_json::json!({
                        "strategy": pr.merge_strategy,
                        "commit_sha": pr.merge_commit_sha
                    }),
                });
            }
        }
    }

    /// Append the raw persisted events, then sort the whole timeline.
    fn finish(mut self) -> Vec<ReviewTimelineEvent> {
        let persisted_events = std::mem::take(&mut self.persisted_events);
        for (event, metadata) in persisted_events {
            let actor = event.actor_id.and_then(|id| self.actor(id));
            self.timeline.push(ReviewTimelineEvent {
                id: format!("event:{}", event.id),
                kind: event.event_type,
                actor,
                original_author: None,
                created_at: event.created_at,
                body: event.body,
                metadata,
            });
        }
        self.timeline.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        self.timeline
    }
}

/// Create a review comment.
/// POST /api/v1/repos/:owner/:name/pulls/:number/comments
#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/comments",
    tag = "Reviews",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "number"),
    ),
    request_body(content = serde_json::Value,
        description = "`path` and `body`, the place in the diff, and `commit_id`: the full id of the commit whose diff was commented on. Without it a `suggestion` cannot be applied: nobody knows which file's lines were counted, so its text is quoted in the body and the `suggestion` of the comment is `null`"),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn create_review_comment(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: user_id,
    }: RepoAuthRead,
    Json(req): Json<CreateReviewCommentRequest>,
) -> impl IntoResponse {
    // Clients of earlier servers do not say which commit's lines a suggestion
    // replaces. Taken for the current one, it would be applied to whatever line
    // has that number now, so it becomes a remark. A malformed one is refused
    // like any other.
    let (body, suggestion) = match req.suggestion {
        Some(suggestion) if req.commit_id.is_none() && !req.body.trim().is_empty() => {
            if let Err(e) = rg_core::review::service::check_suggestion_range(
                req.reply_to_id,
                req.line,
                req.start_line,
                req.side.as_deref(),
                req.start_side.as_deref(),
            ) {
                return AppError::from(e).into_response();
            }
            let body = rg_core::review::service::quote_suggestion(&req.body, &suggestion);
            (body, None)
        }
        suggestion => (req.body, suggestion),
    };
    let commit_id = match req.commit_id {
        None => None,
        commit_id => {
            let checked = async {
                let pr = rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await?;
                commit_of_pull_request(&state, &pr, commit_id).await
            };
            match checked.await {
                Ok(commit_id) => commit_id,
                Err(e) => return AppError::from(e).into_response(),
            }
        }
    };
    match rg_core::review::service::create_review_comment(
        &state.db_pools(),
        repo_model.id,
        number,
        req.review_id,
        user_id,
        req.path,
        req.line,
        req.start_line,
        req.side,
        req.start_side,
        body,
        suggestion,
        commit_id,
        req.reply_to_id,
    )
    .await
    {
        Ok(comment) => {
            start_iteration_on_mention(
                &state,
                comment.pr_id,
                user_id,
                &comment.body,
                &format!("review_comment:{}", comment.id),
            )
            .await;
            let mut response = review_comment_response(
                &state,
                &owner,
                &repo,
                repo_model.id,
                number,
                comment,
                user_id,
            )
            .await;
            if response.status() == StatusCode::OK {
                *response.status_mut() = StatusCode::CREATED;
            }
            response
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/comments/{id}/suggestion/apply",
    tag = "Reviews",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
        ("id" = i64, Path),
    ),
    responses((status = 200, body = serde_json::Value), (status = 409, body = serde_json::Value))
)]
pub async fn apply_review_suggestion(
    State(state): State<AppState>,
    Path((owner, repo, number, id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: actor_gate,
    }: RepoAuthRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
) -> impl IntoResponse {
    let (actor_id, actor, pr, source_repo, source_namespace) = match require_suggestion_source(
        &state,
        actor_gate,
        &owner,
        &repo,
        number,
        &headers,
        grant.as_ref().map(|Extension(grant)| grant),
    )
    .await
    {
        Ok(access) => access,
        Err(error) => return error.into_response(),
    };

    // The commit moves the head branch, so what it owes is in the same operation:
    // whoever applied it may be gone by then (card_71ae11daab64).
    let operation_state = state.clone();
    let applied = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            let applied = rg_core::review::service::apply_suggestion(
                &state.db,
                &state.repo_root,
                &source_repo,
                &source_namespace,
                &pr,
                id,
                &actor,
            )
            .await?;
            after_suggestions_applied(
                &state,
                actor_id,
                &pr,
                &source_repo,
                &source_namespace,
                &applied.commit_sha,
            );
            Ok(applied)
        })
        .await;
    match applied {
        Ok(applied) => {
            let rg_core::review::service::AppliedSuggestion {
                comment,
                commit_sha,
            } = applied;
            match review_comment_responses(
                &state,
                &owner,
                &repo,
                repo_model.id,
                number,
                vec![comment],
                Some(actor_id),
            )
            .await
            {
                Ok(mut comments) => (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "comment": comments.remove(0),
                        "commit_sha": commit_sha,
                    })),
                )
                    .into_response(),
                Err(error) => error.into_response(),
            }
        }
        // "Outdated suggestion" and "branch head changed" carry
        // `rg_core::error::Conflict` and still answer 409; the shape checks carry
        // `InvalidRequest` and answer 400. Matching on the rendered message used
        // to decide both, so a reworded string silently reclassified the outcome
        // and a git or database failure was answered as a bad request.
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/suggestions/apply",
    tag = "Reviews",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    request_body = ApplySuggestionsRequest,
    responses((status = 200, body = serde_json::Value), (status = 409, body = serde_json::Value))
)]
pub async fn apply_review_suggestions(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id: actor_gate,
    }: RepoAuthRead,
    headers: HeaderMap,
    grant: Option<Extension<TokenGrant>>,
    Json(request): Json<ApplySuggestionsRequest>,
) -> impl IntoResponse {
    let (actor_id, actor, pr, source_repo, source_namespace) = match require_suggestion_source(
        &state,
        actor_gate,
        &owner,
        &repo,
        number,
        &headers,
        grant.as_ref().map(|Extension(grant)| grant),
    )
    .await
    {
        Ok(access) => access,
        Err(error) => return error.into_response(),
    };
    // One operation, as in `apply_review_suggestion`.
    let operation_state = state.clone();
    let applied = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            let applied = rg_core::review::service::apply_suggestions(
                &state.db,
                &state.repo_root,
                &source_repo,
                &source_namespace,
                &pr,
                &request.comment_ids,
                &actor,
            )
            .await?;
            after_suggestions_applied(
                &state,
                actor_id,
                &pr,
                &source_repo,
                &source_namespace,
                &applied.commit_sha,
            );
            Ok(applied)
        })
        .await;
    match applied {
        Ok(applied) => {
            applied_suggestions_response(
                &state,
                &owner,
                &repo,
                repo_model.id,
                number,
                applied,
                actor_id,
            )
            .await
        }
        // "Outdated suggestion" and "branch head changed" carry
        // `rg_core::error::Conflict` and still answer 409; the shape checks carry
        // `InvalidRequest` and answer 400. Matching on the rendered message used
        // to decide both, so a reworded string silently reclassified the outcome
        // and a git or database failure was answered as a bad request.
        Err(error) => AppError::from(error).into_response(),
    }
}

// ── Requested reviewers ──────────────────────────────────────────────

#[utoipa::path(
    get,
    path = "/repos/{owner}/{name}/pulls/{number}/reviewers",
    tag = "Reviews",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    responses((status = 200, body = serde_json::Value))
)]
pub async fn list_requested_reviewers(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoRead { .. }: RepoRead,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    let requests = match rg_db::ops::pr_reviewer_request_ops::list_by_pr(&state.db, pr.id).await {
        Ok(requests) => requests,
        Err(error) => return AppError::from(error).into_response(),
    };

    let reviewer_ids: Vec<i64> = requests.iter().map(|request| request.reviewer_id).collect();
    let reviewers = match super::user_ref::accounts_by_id(&state.db, &reviewer_ids).await {
        Ok(reviewers) => reviewers,
        Err(error) => return AppError::from(error).into_response(),
    };

    let mut response = Vec::with_capacity(requests.len());
    for request in requests {
        let Some(username) = reviewers
            .get(&request.reviewer_id)
            .map(|user| user.username.clone())
        else {
            continue;
        };
        response.push(RequestedReviewerResponse {
            id: request.id,
            reviewer_id: request.reviewer_id,
            username,
            requested_by_id: request.requested_by_id,
            created_at: request.created_at,
        });
    }
    (StatusCode::OK, Json(response)).into_response()
}

#[utoipa::path(
    post,
    path = "/repos/{owner}/{name}/pulls/{number}/reviewers",
    tag = "Reviews",
    request_body(content = serde_json::Value),
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
    ),
    responses(
        (status = 201, body = serde_json::Value),
        (status = 403, body = serde_json::Value),
        (status = 409, body = serde_json::Value),
    )
)]
pub async fn request_reviewer(
    State(state): State<AppState>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    RepoAuthRead {
        repo: repo_gate,
        actor_id: actor_gate,
    }: RepoAuthRead,
    Json(body): Json<RequestReviewerRequest>,
) -> impl IntoResponse {
    let (repo_model, actor_id, pr) =
        match require_pr_manager(&state, repo_gate, actor_gate, &owner, &repo, number).await {
            Ok(result) => result,
            Err(error) => return error.into_response(),
        };
    let username = body.username.trim();
    if username.is_empty() {
        return AppError::bad_request("reviewer username is required").into_response();
    }
    let reviewer = match rg_db::ops::user_ops::find_by_username(&state.db, username).await {
        Ok(Some(user)) if user.is_active && user.deleted_at.is_none() => user,
        Ok(_) => return AppError::not_found("reviewer not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    if reviewer.id == pr.author_id {
        return AppError::bad_request("the PR author cannot be requested as a reviewer")
            .into_response();
    }
    // This one leaned even further the wrong way: a failed check became a 400,
    // telling the requester their *reviewer* lacks access to the repository —
    // a statement about someone else that we never actually established.
    let reviewer_can_read =
        match repo_access::may_read(&state, &repo_model, Some(reviewer.id)).await {
            Ok(allowed) => allowed,
            Err(error) => return error.into_response(),
        };
    if !reviewer_can_read {
        return AppError::bad_request("reviewer does not have access to this repository")
            .into_response();
    }
    match rg_db::ops::pr_reviewer_request_ops::find(&state.db, pr.id, reviewer.id).await {
        Ok(Some(_)) => return AppError::conflict("reviewer is already requested").into_response(),
        Ok(None) => {}
        Err(error) => return AppError::from(error).into_response(),
    }

    let model = rg_db::entities::pr_reviewer_request::ActiveModel {
        id: sea_orm::NotSet,
        pr_id: sea_orm::Set(pr.id),
        reviewer_id: sea_orm::Set(reviewer.id),
        requested_by_id: sea_orm::Set(actor_id),
        created_at: sea_orm::Set(chrono::Utc::now()),
    };
    let transaction = match state.db.begin().await {
        Ok(transaction) => transaction,
        Err(error) => return AppError::from(error).into_response(),
    };
    match rg_db::ops::pr_reviewer_request_ops::request(&transaction, repo_model.id, model).await {
        Ok(request) => {
            if let Err(error) = rg_db::ops::pr_event_ops::record(
                &transaction,
                repo_model.id,
                pr.id,
                Some(actor_id),
                "reviewer_requested",
                None,
                serde_json::json!({
                    "request_id": request.id,
                    "reviewer_id": request.reviewer_id,
                    "reviewer": reviewer.username
                }),
            )
            .await
            {
                return AppError::from(error).into_response();
            }
            if let Err(error) = transaction.commit().await {
                return AppError::from(error).into_response();
            }
            rg_core::review::service::notify_review_requested(
                &state.db_pools(),
                pr.id,
                request.reviewer_id,
                actor_id,
            );
            (
                StatusCode::CREATED,
                Json(RequestedReviewerResponse {
                    id: request.id,
                    reviewer_id: request.reviewer_id,
                    username: reviewer.username,
                    requested_by_id: request.requested_by_id,
                    created_at: request.created_at,
                }),
            )
                .into_response()
        }
        // `(pr_id, reviewer_id)` is unique; the lookup above catches a request
        // that already existed, so this is the one that lost a race with a
        // concurrent request for the same reviewer.
        Err(error) if rg_db::is_unique_violation_anyhow(&error) => {
            AppError::conflict("reviewer is already requested").into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/{number}/reviewers/{username}",
    tag = "Reviews",
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
        ("username" = String, Path),
    ),
    responses((status = 204), (status = 404, body = serde_json::Value))
)]
pub async fn remove_requested_reviewer(
    State(state): State<AppState>,
    Path((owner, repo, number, username)): Path<(String, String, i64, String)>,
    RepoAuthRead {
        repo: repo_gate,
        actor_id: actor_gate,
    }: RepoAuthRead,
) -> impl IntoResponse {
    let (repo_model, actor_id, pr) =
        match require_pr_manager(&state, repo_gate, actor_gate, &owner, &repo, number).await {
            Ok(result) => result,
            Err(error) => return error.into_response(),
        };
    let reviewer = match rg_db::ops::user_ops::find_by_username(&state.db, &username).await {
        Ok(Some(user)) => user,
        Ok(None) => return AppError::not_found("requested reviewer not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    let transaction = match state.db.begin().await {
        Ok(transaction) => transaction,
        Err(error) => return AppError::from(error).into_response(),
    };
    match rg_db::ops::pr_reviewer_request_ops::delete(&transaction, pr.id, reviewer.id).await {
        Ok(0) => AppError::not_found("requested reviewer not found").into_response(),
        Ok(_) => {
            if let Err(error) = rg_db::ops::pr_event_ops::record(
                &transaction,
                repo_model.id,
                pr.id,
                Some(actor_id),
                "reviewer_removed",
                None,
                serde_json::json!({
                    "reviewer_id": reviewer.id,
                    "reviewer": reviewer.username
                }),
            )
            .await
            {
                return AppError::from(error).into_response();
            }
            if let Err(error) = transaction.commit().await {
                return AppError::from(error).into_response();
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

// ── Review thread resolution ─────────────────────────────────────────

#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/pulls/{number}/comments/{id}/resolution",
    tag = "Reviews",
    request_body(content = serde_json::Value),
    params(
        ("owner" = String, Path),
        ("name" = String, Path),
        ("number" = i64, Path),
        ("id" = i64, Path),
    ),
    responses((status = 200, body = serde_json::Value), (status = 403, body = serde_json::Value))
)]
pub async fn set_thread_resolution(
    State(state): State<AppState>,
    Path((owner, repo, number, comment_id)): Path<(String, String, i64, i64)>,
    RepoAuthRead {
        repo: repo_model,
        actor_id,
    }: RepoAuthRead,
    Json(body): Json<SetThreadResolutionRequest>,
) -> impl IntoResponse {
    let pr = match rg_core::pull_request::get_pr(&state.db, &owner, &repo, number).await {
        Ok(pr) => pr,
        Err(e) => return AppError::from(e).into_response(),
    };
    let root = match rg_core::review::service::get_thread_root(&state.db, pr.id, comment_id).await {
        Ok(root) => root,
        Err(e) => return AppError::from(e).into_response(),
    };
    let can_write = match repo_access::may_write(&state, &repo_model, Some(actor_id)).await {
        Ok(allowed) => allowed,
        Err(error) => return error.into_response(),
    };
    if root.author_id != actor_id && pr.author_id != actor_id && !can_write {
        return AppError::forbidden(
            "only the thread author, PR author, or a repository writer may resolve this thread",
        )
        .into_response();
    }

    match rg_core::review::service::set_thread_resolved(
        &state.db,
        pr.id,
        root.id,
        actor_id,
        body.resolved,
    )
    .await
    {
        Ok(comment) => {
            review_comment_response(
                &state,
                &owner,
                &repo,
                repo_model.id,
                number,
                comment,
                actor_id,
            )
            .await
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

// ── Extra request types ───────────────────────────────────────────────

#[derive(Deserialize)]
pub struct DismissReviewRequest {
    pub message: String,
}
/// Edit a review comment — its author, or a repository administrator
/// (card_60961272e1ba).
#[utoipa::path(
    patch,
    path = "/repos/{owner}/{name}/pulls/{number}/comments/{id}",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "pull request number"),
        ("id" = i64, Path, description = "comment id"),
    ),
    request_body = crate::api::issues::EditCommentRequest,
    responses(
        (status = 200, description = "Edited", body = serde_json::Value),
        (status = 400, description = "Empty body", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Neither its author nor an administrator", body = serde_json::Value),
        (status = 404, description = "No such comment on this pull request", body = serde_json::Value),
    ),
)]
pub async fn edit_review_comment(
    State(state): State<AppState>,
    Path((owner, repo_name, number, id)): Path<(String, String, i64, i64)>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
    Json(req): Json<crate::api::issues::EditCommentRequest>,
) -> impl IntoResponse {
    let id = match review_comment_in_pr(&state, repo.id, number, id).await {
        Ok(comment) => comment.id,
        Err(e) => return e.into_response(),
    };
    let moderator = match crate::api::issues::comment_moderator(&state, &repo, actor_id).await {
        Ok(moderator) => moderator,
        Err(e) => return e.into_response(),
    };
    match rg_core::issue::moderation::edit_review_comment(
        &state.db, repo.id, number, id, moderator, &req.body,
    )
    .await
    {
        Ok(comment) => {
            review_comment_response(
                &state, &owner, &repo_name, repo.id, number, comment, actor_id,
            )
            .await
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Delete a review comment and its attachments — its author, or a repository
/// administrator. A comment others replied to is refused (card_60961272e1ba).
#[utoipa::path(
    delete,
    path = "/repos/{owner}/{name}/pulls/{number}/comments/{id}",
    tag = "Pull Requests",
    params(
        ("owner" = String, Path, description = "owner"),
        ("name" = String, Path, description = "name"),
        ("number" = i64, Path, description = "pull request number"),
        ("id" = i64, Path, description = "comment id"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Neither its author nor an administrator", body = serde_json::Value),
        (status = 404, description = "No such comment on this pull request", body = serde_json::Value),
        (status = 409, description = "Others replied to it", body = serde_json::Value),
    ),
)]
pub async fn delete_review_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
    RepoAuthRead { repo, actor_id }: RepoAuthRead,
) -> impl IntoResponse {
    let id = match review_comment_in_pr(&state, repo.id, number, id).await {
        Ok(comment) => comment.id,
        Err(e) => return e.into_response(),
    };
    let moderator = match crate::api::issues::comment_moderator(&state, &repo, actor_id).await {
        Ok(moderator) => moderator,
        Err(e) => return e.into_response(),
    };
    match rg_core::issue::moderation::delete_review_comment(
        &state.db,
        state.blob_storage.as_ref(),
        repo.id,
        number,
        id,
        moderator,
    )
    .await
    {
        Ok(comment) => {
            let actor =
                rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, actor_id).await;
            rg_core::audit::record(
                &state.db,
                &actor,
                "review_comment.delete",
                Some("review_comment"),
                Some(comment.id),
                Some(&format!("{owner}/{name}!{number}")),
                Some(&headers),
                Some(serde_json::json!({ "pr_id": comment.pr_id, "author_id": comment.author_id })),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

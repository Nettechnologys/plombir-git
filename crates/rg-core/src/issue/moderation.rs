//! Editing and deleting what was written into an issue or a pull request
//! (card_60961272e1ba).
//!
//! A comment is its author's to edit and to delete; a repository
//! administrator may do both too, which is how a pasted secret or abuse gets
//! taken down. Whether the caller administers the repository is the HTTP
//! gate's decision and arrives here as `administers` — this module decides
//! only the row-level half, "is it yours".
//!
//! A review comment's text is also copied into the pull request's timeline
//! event; editing it rewrites that copy and deleting it removes the event, or a
//! secret taken down from the comment would still be read from the timeline.
//!
//! The attachments go with what they were uploaded into, their files last: see
//! `crate::attachment::Removal`.

use anyhow::Result;
use sea_orm::DatabaseConnection;

use rg_db::entities::issue::Model as Issue;
use rg_db::entities::issue_comment::Model as IssueComment;
use rg_db::entities::pull_request::Model as PullRequest;
use rg_db::entities::review_comment::Model as ReviewComment;

use crate::attachment::Removal;
use crate::blob_storage::BlobStorage;

/// Who is acting on a comment.
#[derive(Clone, Copy, Debug)]
pub struct Moderator {
    pub actor_id: i64,
    /// The caller administers the repository the comment lives in.
    pub administers: bool,
}

impl Moderator {
    fn may_change(self, author_id: i64, what: &str) -> Result<()> {
        if self.administers || self.actor_id == author_id {
            return Ok(());
        }
        Err(crate::error::forbidden(format!(
            "only its author or a repository administrator may change this {what}"
        )))
    }
}

fn checked_body(body: &str) -> Result<()> {
    if body.trim().is_empty() {
        return Err(crate::error::invalid_request(
            "comment body cannot be empty",
        ));
    }
    crate::text_limits::check("body", body, crate::text_limits::MAX_BODY_CHARS)
}

/// The issue comment `comment_id`, if it lives in `repo_id`.
async fn issue_comment_in(
    db: &DatabaseConnection,
    repo_id: i64,
    comment_id: i64,
) -> Result<IssueComment> {
    let comment = rg_db::ops::issue_comment_ops::find_by_id(db, comment_id)
        .await?
        .ok_or_else(|| crate::error::not_found("comment"))?;
    rg_db::ops::issue_ops::find_by_id(db, comment.issue_id)
        .await?
        .filter(|issue| issue.repo_id == repo_id)
        .ok_or_else(|| crate::error::not_found("comment"))?;
    Ok(comment)
}

/// The review comment `comment_id`, if it is on pull request `number` of
/// `repo_id`.
async fn review_comment_in(
    db: &DatabaseConnection,
    repo_id: i64,
    number: i64,
    comment_id: i64,
) -> Result<ReviewComment> {
    let comment = rg_db::ops::review_comment_ops::find_by_id(db, comment_id)
        .await?
        .ok_or_else(|| crate::error::not_found("comment"))?;
    rg_db::ops::pull_request_ops::find_by_id(db, comment.pr_id)
        .await?
        .filter(|pr| pr.repo_id == repo_id && pr.number == number)
        .ok_or_else(|| crate::error::not_found("comment"))?;
    Ok(comment)
}

/// Replace the body of an issue comment.
pub async fn edit_issue_comment(
    db: &DatabaseConnection,
    repo_id: i64,
    comment_id: i64,
    moderator: Moderator,
    body: &str,
) -> Result<IssueComment> {
    checked_body(body)?;
    let comment = issue_comment_in(db, repo_id, comment_id).await?;
    moderator.may_change(comment.author_id, "comment")?;
    rg_db::ops::issue_comment_ops::update_body(db, comment.id, body)
        .await?
        .ok_or_else(|| crate::error::not_found("comment"))
}

/// Delete an issue comment and the attachments uploaded into it.
pub async fn delete_issue_comment(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    comment_id: i64,
    moderator: Moderator,
) -> Result<IssueComment> {
    let comment = issue_comment_in(db, repo_id, comment_id).await?;
    moderator.may_change(comment.author_id, "comment")?;
    let removal = Removal::declare(
        db,
        storage,
        rg_db::ops::attachment_ops::in_issue_comment(comment.id),
    )
    .await?;
    match rg_db::ops::issue_comment_ops::delete_with_attachments(db, comment.id).await? {
        Some(blob_keys) => removal.finish(blob_keys).await,
        None => {
            removal.withdraw().await;
            return Err(crate::error::not_found("comment"));
        }
    }
    Ok(comment)
}

/// Replace the body of a review comment.
pub async fn edit_review_comment(
    db: &DatabaseConnection,
    repo_id: i64,
    number: i64,
    comment_id: i64,
    moderator: Moderator,
    body: &str,
) -> Result<ReviewComment> {
    checked_body(body)?;
    let comment = review_comment_in(db, repo_id, number, comment_id).await?;
    moderator.may_change(comment.author_id, "comment")?;
    let edited = rg_db::ops::review_comment_ops::update_body(db, comment.id, body)
        .await?
        .ok_or_else(|| crate::error::not_found("comment"))?;
    // The timeline event that recorded the comment kept a copy of its text.
    let events = rg_db::ops::pr_event_ops::ids_for_comment(db, comment.pr_id, comment.id).await?;
    rg_db::ops::pr_event_ops::replace_bodies(db, &events, body).await?;
    Ok(edited)
}

/// Delete a review comment and its attachments.
///
/// A comment others replied to opens their thread — its position, its
/// resolution — and taking it away would strand the replies. It is refused
/// until the replies are gone; editing it stays possible.
pub async fn delete_review_comment(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    number: i64,
    comment_id: i64,
    moderator: Moderator,
) -> Result<ReviewComment> {
    use rg_db::ops::review_comment_ops::ReviewCommentDeletion;

    let comment = review_comment_in(db, repo_id, number, comment_id).await?;
    moderator.may_change(comment.author_id, "comment")?;
    let removal = Removal::declare(
        db,
        storage,
        rg_db::ops::attachment_ops::in_review_comment(comment.id),
    )
    .await?;
    match rg_db::ops::review_comment_ops::delete_with_attachments(db, comment.id).await? {
        ReviewCommentDeletion::Deleted { blob_keys } => removal.finish(blob_keys).await,
        ReviewCommentDeletion::Gone => {
            removal.withdraw().await;
            return Err(crate::error::not_found("comment"));
        }
        ReviewCommentDeletion::HasReplies => {
            removal.withdraw().await;
            return Err(crate::error::conflict(
                "this comment opens a thread others replied to; delete the replies first",
            ));
        }
    }
    // And the timeline events that copied its text.
    let events = rg_db::ops::pr_event_ops::ids_for_comment(db, comment.pr_id, comment.id).await?;
    rg_db::ops::pr_event_ops::delete_by_ids(db, &events).await?;
    Ok(comment)
}

/// What a deletion answered, taking the declared `removal` back if whoever asked for it
/// may not delete any more: nothing goes then.
async fn unless_refused<'a, T>(
    deletion: Result<T>,
    removal: Removal<'a>,
) -> Result<(T, Removal<'a>)> {
    match deletion {
        Ok(answer) => Ok((answer, removal)),
        Err(error) => {
            if error.is::<rg_db::ops::administration_ops::NotAdministrator>() {
                removal.withdraw().await;
            }
            Err(error)
        }
    }
}

/// Delete issue `number` of `repo_id` with everything in it — its comments,
/// labels, attachments. Repository administrators only; the caller has decided
/// that, and the transaction that deletes asks it of `actor_id` once more. The
/// search index follows by its own trigger. The number is retired, not freed: the
/// next issue does not inherit `#number`.
pub async fn delete_issue(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    number: i64,
    actor_id: i64,
) -> Result<Issue> {
    let issue = rg_db::ops::issue_ops::find_by_repo_and_number(db, repo_id, number)
        .await?
        .ok_or_else(|| crate::error::not_found("issue"))?;
    let removal =
        Removal::declare(db, storage, rg_db::ops::attachment_ops::in_issue(issue.id)).await?;
    // Spent before the row goes: if the delete then fails the number is
    // merely skipped, never handed to the next issue while links to this one
    // still exist.
    rg_db::ops::repo_number_floor_ops::retire(
        db,
        repo_id,
        rg_db::ops::repo_number_floor_ops::NumberSpace::Issue,
        issue.number,
    )
    .await?;
    let deletion =
        rg_db::ops::issue_ops::delete_with_attachments(db, Some(actor_id), repo_id, issue.id).await;
    let (deletion, removal) = unless_refused(deletion, removal).await?;
    match deletion {
        Some(blob_keys) => removal.finish(blob_keys).await,
        None => {
            removal.withdraw().await;
            return Err(crate::error::not_found("issue"));
        }
    }
    // Notifications and subscriptions point at the issue by a polymorphic
    // subject, which no foreign key can follow.
    crate::notification::thread::forget_subject(
        db,
        crate::notification::thread::SubjectKind::Issue,
        issue.id,
    )
    .await?;
    Ok(issue)
}

/// Why a pull request was not deleted, beyond "no such pull request".
const MERGED_PR_IS_NOT_DELETABLE: &str =
    "a merged pull request is the record of commits in its base branch and cannot be deleted";

/// What became of a pull request that was to be deleted.
pub enum PullRequestRemoval {
    Deleted(Box<PullRequest>),
    /// It was merged after all, and its row says so now. The merge's hooks may
    /// never have run.
    Merged(Box<crate::pull_request::MergeResult>),
}

/// Delete pull request `number` of `repository` with everything in it — review
/// comments, reviews, reviewer requests, its timeline, attachments, a pending
/// merge-queue entry, notifications and subscriptions — and cancel the CI it
/// still has running (card_ee4f318c50f1). Repository administrators only; the
/// caller has decided that, and the transaction that deletes asks it of `actor_id`
/// once more.
///
/// Only an `open` or `closed` pull request goes. A merged one is the record of
/// commits that are now in its base branch, and one being merged — by hand or
/// by the queue — is about to be: both are a conflict, not a missing resource.
/// The lock of its merge is held from before the state is read to the end, so no
/// merge begins meanwhile. No lock is waited for, so the merge queue, which asks
/// for this one while it holds its own, cannot block it. The deleting transaction
/// looks at the state once more, for servers that know nothing of the lock.
///
/// Two kinds of refs go with it: a queued entry's `refs/merge-queue/<id>`, which
/// cancelling the entry removes, and the ones that keep its commits
/// ([`crate::pull_request::held_commits`]), removed once the row is gone.
/// `refs/pull/N/head` is only the name its pipelines are recorded under.
pub async fn delete_pull_request(
    db: &impl crate::db::DbPools,
    storage: &dyn BlobStorage,
    repo_root: &std::path::Path,
    repository: &rg_db::entities::repository::Model,
    number: i64,
    actor_id: i64,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<PullRequestRemoval> {
    use crate::pull_request::merge_queue::{self, CancelOutcome};
    use crate::pull_request::StateChange;
    use rg_db::ops::pull_request_ops::PrDeletion;

    let pools = db.owned();
    let db = db.read();
    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(db, repository.id, number)
        .await?
        .ok_or_else(|| crate::error::not_found("pull request"))?;
    let no_merge =
        match crate::pull_request::begin_state_change(&pools, repo_root, pr.id, delivery_tracker)
            .await?
        {
            StateChange::Allowed(lock) => lock,
            StateChange::Merged(merged) => return Ok(PullRequestRemoval::Merged(merged)),
        };
    let pr = rg_db::ops::pull_request_ops::find_by_id(db, pr.id)
        .await?
        .ok_or_else(|| crate::error::not_found("pull request"))?;
    if pr.was_merged() || (pr.state != "open" && pr.state != "closed") {
        return Err(crate::error::conflict(MERGED_PR_IS_NOT_DELETABLE));
    }
    if merge_queue::cancel(db, repo_root, repository, &pr, actor_id).await?
        == CancelOutcome::AlreadyMerging
    {
        return Err(crate::error::conflict(
            "the merge queue is merging this pull request; wait for it to finish",
        ));
    }
    crate::pull_request::ci::cancel_pull_request_ci(db, &pr, "the pull request was deleted").await;

    let namespace =
        crate::repo::service::repository_namespace_name(db, repository.owner_id, repository.org_id)
            .await?;
    let repo_path = repo_root.join(format!("{namespace}/{}.git", repository.name));
    let removal = Removal::declare(
        db,
        storage,
        rg_db::ops::attachment_ops::in_pull_request(pr.id),
    )
    .await?;
    let deletion = rg_db::ops::pull_request_ops::delete_with_dependents(
        db,
        Some(actor_id),
        repository.id,
        pr.id,
    )
    .await;
    let (deletion, removal) = unless_refused(deletion, removal).await?;
    match deletion {
        PrDeletion::Deleted { blob_keys } => removal.finish(blob_keys).await,
        PrDeletion::Gone => {
            removal.withdraw().await;
            return Err(crate::error::not_found("pull request"));
        }
        PrDeletion::Refused { .. } => {
            removal.withdraw().await;
            return Err(crate::error::conflict(MERGED_PR_IS_NOT_DELETABLE));
        }
    }
    no_merge
        .scope(crate::pull_request::held_commits::forget(&repo_path, pr.id))
        .await;
    crate::notification::thread::forget_subject(
        db,
        crate::notification::thread::SubjectKind::PullRequest,
        pr.id,
    )
    .await?;
    Ok(PullRequestRemoval::Deleted(Box::new(pr)))
}

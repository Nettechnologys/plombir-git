//! Database operations for Issue, pull-request and comment attachments.

use anyhow::{Context, Result};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::*;

use crate::entities::attachment::{
    self, ActiveModel as AttachmentActiveModel, Entity as AttachmentEntity,
    Model as AttachmentModel,
};
use crate::entities::{issue_comment, review_comment};
use crate::ops::comment_kind::{CommentKind, COMMENTS_PER_QUERY};

/// Record an attachment. An error that is not [`crate::CommitOutcomeUnknown`]
/// leaves no row.
pub async fn create(
    db: &DatabaseConnection,
    model: AttachmentActiveModel,
) -> Result<AttachmentModel> {
    let transaction = db.begin().await.context("db: begin create attachment")?;
    let created = model
        .insert(&transaction)
        .await
        .context("db: create attachment")?;
    crate::commit_transaction(transaction, "db: commit create attachment").await?;
    Ok(created)
}

/// Read an attachment by its instance-wide primary key.
///
/// The row carries no proof of who may see it, so the caller is what keeps it
/// inside the right repository: `rg_core::attachment::get_attachment` is the
/// one anchor, and it answers 404 unless `attachment.repo_id` is the
/// repository the request was gated on and the target matches. That is the
/// whole reason the lookup by `uuid` is gone — it did the same thing by a key
/// nobody could anchor at all, had no callers, and was one autocomplete away
/// from a handler skipping the compare (card_07c571dfdf95). The guard test
/// `the_unscoped_row_primitives_are_only_reachable_from_the_files_that_anchor_them`
/// keeps the reader below reachable only from the anchor.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<AttachmentModel>> {
    AttachmentEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find attachment by id")
}

/// Check whether durable metadata owns an exact blob-storage key.
///
/// The startup recovery journal is the only caller: attachment publication
/// writes request-private bytes before it can insert the row, so recovery must
/// prove the row absent before deleting an interrupted publication. The blob
/// key is instance-wide unique and indexed by the attachment migration.
pub async fn exists_by_blob_key(db: &DatabaseConnection, blob_key: &str) -> Result<bool> {
    let named = Condition::all().add(attachment::Column::BlobKey.eq(blob_key));
    Ok(crate::find_decided::<AttachmentEntity>(db, named)
        .await
        .context("db: find attachment by blob key")?
        .is_some())
}

/// The attachment whose file is kept under `uuid` in repository `repo_id`, once
/// every transaction that may be changing it is decided. For recovery, which
/// finds files and asks whose they are.
pub async fn find_decided(
    db: &DatabaseConnection,
    repo_id: i64,
    uuid: &str,
) -> Result<Option<AttachmentModel>> {
    let named = Condition::all()
        .add(attachment::Column::RepoId.eq(repo_id))
        .add(attachment::Column::Uuid.eq(uuid));
    crate::find_decided::<AttachmentEntity>(db, named)
        .await
        .context("db: find the attachment of a file")
}

pub async fn list_by_issue(
    db: &DatabaseConnection,
    repo_id: i64,
    issue_id: i64,
) -> Result<Vec<AttachmentModel>> {
    list_for_target(db, repo_id, attachment::Column::IssueId, issue_id).await
}

pub async fn list_by_pull_request(
    db: &DatabaseConnection,
    repo_id: i64,
    pull_request_id: i64,
) -> Result<Vec<AttachmentModel>> {
    list_for_target(
        db,
        repo_id,
        attachment::Column::PullRequestId,
        pull_request_id,
    )
    .await
}

pub async fn list_by_issue_comment(
    db: &DatabaseConnection,
    repo_id: i64,
    comment_id: i64,
) -> Result<Vec<AttachmentModel>> {
    list_for_target(db, repo_id, attachment::Column::IssueCommentId, comment_id).await
}

pub async fn list_by_review_comment(
    db: &DatabaseConnection,
    repo_id: i64,
    comment_id: i64,
) -> Result<Vec<AttachmentModel>> {
    list_for_target(db, repo_id, attachment::Column::ReviewCommentId, comment_id).await
}

async fn list_for_target(
    db: &DatabaseConnection,
    repo_id: i64,
    column: attachment::Column,
    target_id: i64,
) -> Result<Vec<AttachmentModel>> {
    AttachmentEntity::find()
        .filter(attachment::Column::RepoId.eq(repo_id))
        .filter(column.eq(target_id))
        .order_by_asc(attachment::Column::CreatedAt)
        .order_by_asc(attachment::Column::Id)
        .all(db)
        .await
        .context("db: list attachments for target")
}

/// The attachments of `comment_ids`, each beside the id of its comment, in the
/// order the list of one comment has.
pub async fn list_by_comments(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_ids: &[i64],
) -> Result<Vec<(i64, AttachmentModel)>> {
    let column = match kind {
        CommentKind::Issue => attachment::Column::IssueCommentId,
        CommentKind::Review => attachment::Column::ReviewCommentId,
    };
    let mut found = Vec::new();
    for ids in comment_ids.chunks(COMMENTS_PER_QUERY) {
        let rows = AttachmentEntity::find()
            .filter(attachment::Column::RepoId.eq(repo_id))
            .filter(column.is_in(ids.iter().copied()))
            .order_by_asc(attachment::Column::CreatedAt)
            .order_by_asc(attachment::Column::Id)
            .all(db)
            .await
            .context("db: list the attachments of comments")?;
        found.extend(rows.into_iter().filter_map(|row| {
            let comment = match kind {
                CommentKind::Issue => row.issue_comment_id,
                CommentKind::Review => row.review_comment_id,
            };
            comment.map(|comment| (comment, row))
        }));
    }
    Ok(found)
}

/// The attachments of an issue, and those of its comments. Two conditions, because
/// for one that joins them with OR MySQL uses neither index.
pub fn in_issue(issue_id: i64) -> Vec<SimpleExpr> {
    let comments = sea_query::Query::select()
        .column(issue_comment::Column::Id)
        .from(issue_comment::Entity)
        .and_where(issue_comment::Column::IssueId.eq(issue_id))
        .to_owned();
    vec![
        attachment::Column::IssueId.eq(issue_id),
        attachment::Column::IssueCommentId.in_subquery(comments),
    ]
}

/// The attachments of a pull request, and those of its review comments, as in
/// [`in_issue`].
pub fn in_pull_request(pr_id: i64) -> Vec<SimpleExpr> {
    let comments = sea_query::Query::select()
        .column(review_comment::Column::Id)
        .from(review_comment::Entity)
        .and_where(review_comment::Column::PrId.eq(pr_id))
        .to_owned();
    vec![
        attachment::Column::PullRequestId.eq(pr_id),
        attachment::Column::ReviewCommentId.in_subquery(comments),
    ]
}

/// The attachments of one issue comment.
pub fn in_issue_comment(comment_id: i64) -> Vec<SimpleExpr> {
    vec![attachment::Column::IssueCommentId.eq(comment_id)]
}

/// The attachments of one review comment.
pub fn in_review_comment(comment_id: i64) -> Vec<SimpleExpr> {
    vec![attachment::Column::ReviewCommentId.eq(comment_id)]
}

/// The keys the files of `these` attachments have in the blob storage. Each of
/// `these` is asked for on its own.
pub async fn blob_keys<C: ConnectionTrait>(db: &C, these: Vec<SimpleExpr>) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for these in these {
        let found: Vec<String> = AttachmentEntity::find()
            .select_only()
            .column(attachment::Column::BlobKey)
            .filter(these)
            .order_by_asc(attachment::Column::Id)
            .into_tuple()
            .all(db)
            .await
            .context("db: list the files of attachments")?;
        keys.extend(found);
    }
    Ok(keys)
}

/// Delete the attachments that hang on `rows`, and return the keys of their files.
/// Each of `rows` is a column that names what an attachment hangs on, with the ids
/// of that; the transaction holds those rows.
///
/// One column at a time, as each has an index. For a condition that joins two of
/// them with OR MySQL uses neither, reads every attachment there is and keeps them
/// locked until the transaction ends. They are locked as they are read, because a
/// plain read may answer from before the rows they hang on were held.
pub(crate) async fn delete_all(
    transaction: &DatabaseTransaction,
    rows: &[(attachment::Column, &[i64])],
) -> Result<Vec<String>> {
    let mut found = std::collections::BTreeMap::new();
    for (column, ids) in rows {
        for ids in ids.chunks(COMMENTS_PER_QUERY) {
            let hanging: Vec<(i64, String)> = AttachmentEntity::find()
                .select_only()
                .column(attachment::Column::Id)
                .column(attachment::Column::BlobKey)
                .filter(column.is_in(ids.iter().copied()))
                .lock_exclusive()
                .into_tuple()
                .all(transaction)
                .await
                .context("db: lock attachments with what they hang on")?;
            found.extend(hanging);
        }
    }
    let ids: Vec<i64> = found.keys().copied().collect();
    for ids in ids.chunks(COMMENTS_PER_QUERY) {
        AttachmentEntity::delete_many()
            .filter(attachment::Column::Id.is_in(ids.iter().copied()))
            .exec(transaction)
            .await
            .context("db: delete attachments with what they hang on")?;
    }
    Ok(found.into_values().collect())
}

pub async fn repo_size(db: &DatabaseConnection, repo_id: i64) -> Result<i64> {
    let (_, bytes) = super::aggregate::count_and_sum(
        db,
        AttachmentEntity::find().filter(attachment::Column::RepoId.eq(repo_id)),
        attachment::Column::Id,
        attachment::Column::Size,
        "db: sum repository attachment sizes",
    )
    .await?;
    Ok(bytes)
}

/// The bytes of `repo_id`'s attachments up to and including `through_id`.
///
/// The post-commit quota recheck sums this rather than the whole repository,
/// so that of two uploads that both committed past the line only the later one
/// — the one whose prefix includes the other — finds itself over it.
pub async fn repo_size_through(
    db: &DatabaseConnection,
    repo_id: i64,
    through_id: i64,
) -> Result<i64> {
    let (_, bytes) = super::aggregate::count_and_sum(
        db,
        AttachmentEntity::find()
            .filter(attachment::Column::RepoId.eq(repo_id))
            .filter(attachment::Column::Id.lte(through_id)),
        attachment::Column::Id,
        attachment::Column::Size,
        "db: sum repository attachment sizes up to one attachment",
    )
    .await?;
    Ok(bytes)
}

pub async fn increment_download_count(db: &DatabaseConnection, id: i64) -> Result<()> {
    AttachmentEntity::update_many()
        .col_expr(
            attachment::Column::DownloadCount,
            Expr::col(attachment::Column::DownloadCount).add(1),
        )
        .filter(attachment::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: increment attachment download count")?;
    Ok(())
}

/// Delete an attachment by id. `Ok(false)` means no such row.
///
/// The caller's scope lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin delete attachment")?;
    let result = AttachmentEntity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete attachment")?;
    crate::commit_transaction(transaction, "db: commit delete attachment").await?;
    Ok(result.rows_affected > 0)
}

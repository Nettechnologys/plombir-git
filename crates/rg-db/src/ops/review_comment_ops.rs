//! Database operations for review comments.

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::review_comment::{
    self, ActiveModel, Entity as CommentEntity, Model as ReviewComment,
};

/// Find a comment by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<ReviewComment>> {
    CommentEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find review comment by id")
}

/// List all comments for a PR (across all reviews), oldest first, the id
/// breaking a tie of one second (see `issue_comment_ops::list_by_issue`).
pub async fn list_by_pr(db: &DatabaseConnection, pr_id: i64) -> Result<Vec<ReviewComment>> {
    CommentEntity::find()
        .filter(review_comment::Column::PrId.eq(pr_id))
        .order_by_asc(review_comment::Column::CreatedAt)
        .order_by_asc(review_comment::Column::Id)
        .all(db)
        .await
        .context("db: list review comments by PR")
}

/// Create a new review comment.
pub async fn create<C: ConnectionTrait>(db: &C, model: ActiveModel) -> Result<ReviewComment> {
    model.insert(db).await.context("db: create review comment")
}

/// Update a review comment.
pub async fn update<C: ConnectionTrait>(db: &C, model: ActiveModel) -> Result<ReviewComment> {
    model.update(db).await.context("db: update review comment")
}

/// Replace a review comment's body, stamping `updated_at`. `None` when the
/// row is gone.
pub async fn update_body(
    db: &DatabaseConnection,
    id: i64,
    body: &str,
) -> Result<Option<ReviewComment>> {
    let updated = CommentEntity::update_many()
        .col_expr(review_comment::Column::Body, sea_query::Expr::value(body))
        .col_expr(
            review_comment::Column::UpdatedAt,
            sea_query::Expr::value(chrono::Utc::now()),
        )
        .filter(review_comment::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: edit review comment")?;
    if updated.rows_affected == 0 {
        return Ok(None);
    }
    find_by_id(db, id).await
}

/// What became of a review comment that was to be deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewCommentDeletion {
    /// It is gone. What is left of its attachments are the files under these
    /// keys of the blob storage.
    Deleted { blob_keys: Vec<String> },
    /// It was gone already.
    Gone,
    /// Others replied to it, and it stays.
    HasReplies,
}

/// Delete a review comment nobody replied to.
pub async fn delete_with_attachments(
    db: &DatabaseConnection,
    id: i64,
) -> Result<ReviewCommentDeletion> {
    crate::contention::retry_transaction("delete review comment", || async move {
        let txn = db
            .begin()
            .await
            .context("db: begin review comment delete")?;
        let comment = CommentEntity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await
            .context("db: lock review comment")?;
        if comment.is_none() {
            return Ok(ReviewCommentDeletion::Gone);
        }
        let replies = CommentEntity::find()
            .filter(review_comment::Column::ReplyToId.eq(id))
            .count(&txn)
            .await
            .context("db: count review comment replies")?;
        if replies > 0 {
            return Ok(ReviewCommentDeletion::HasReplies);
        }
        let blob_keys = crate::ops::attachment_ops::delete_all(
            &txn,
            &[(crate::entities::attachment::Column::ReviewCommentId, &[id])],
        )
        .await?;
        CommentEntity::delete_by_id(id)
            .exec(&txn)
            .await
            .context("db: delete review comment")?;
        txn.commit()
            .await
            .context("db: commit review comment delete")?;
        Ok(ReviewCommentDeletion::Deleted { blob_keys })
    })
    .await
}

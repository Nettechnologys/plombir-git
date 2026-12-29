//! Database operations for issue comments.

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::issue_comment::{
    self, ActiveModel, Entity as CommentEntity, Model as Comment,
};

/// Find a comment by id.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Comment>> {
    CommentEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find issue comment by id")
}

/// List comments for an issue, ordered by creation time.
///
/// The id breaks a tie: an import writes the source's timestamps, and a bot or
/// a migration can leave several comments in one second (card_ba4dab292b1c).
pub async fn list_by_issue(db: &DatabaseConnection, issue_id: i64) -> Result<Vec<Comment>> {
    CommentEntity::find()
        .filter(issue_comment::Column::IssueId.eq(issue_id))
        .order_by_asc(issue_comment::Column::CreatedAt)
        .order_by_asc(issue_comment::Column::Id)
        .all(db)
        .await
        .context("db: list issue comments")
}

/// The comments `ids`, those that are still there, in no order.
pub async fn find_by_ids(db: &impl ConnectionTrait, ids: &[i64]) -> Result<Vec<Comment>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    CommentEntity::find()
        .filter(issue_comment::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .context("db: find issue comments by ids")
}

/// Every account that wrote a comment on `issue_id`, once each.
pub async fn authors_of_issue(db: &DatabaseConnection, issue_id: i64) -> Result<Vec<i64>> {
    CommentEntity::find()
        .select_only()
        .column(issue_comment::Column::AuthorId)
        .distinct()
        .filter(issue_comment::Column::IssueId.eq(issue_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: list the authors of an issue's comments")
}

/// The comments a reader who does not see all of them sees.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    /// The accounts whose comments it sees.
    pub authors: Vec<i64>,
    /// Comments holding earlier questions, only while their published text matches.
    pub comments: Vec<i64>,
}

/// `issue_id`'s comments in the order [`list_by_issue`] gives — all of them,
/// or the page `page` names as `(offset, limit)`, cut by the database.
///
/// With `only`, the comments written here by one of its accounts — none imported
/// from another platform — and those it names, and the page is cut after that
/// filter, so a short page means the end even for a reader who sees fewer.
///
/// The two halves of a page travel together: an `OFFSET` without a `LIMIT`
/// is a syntax error on SQLite.
pub async fn list_page_by_issue(
    db: &DatabaseConnection,
    issue_id: i64,
    only: Option<&Shown>,
    page: Option<(u64, u64)>,
) -> Result<Vec<Comment>> {
    let mut query = CommentEntity::find().filter(issue_comment::Column::IssueId.eq(issue_id));
    if let Some(only) = only {
        use crate::entities::agent_run_question as question;
        // Test the version in the very SELECT that returns the body. Filtering
        // a page in memory would let a withdrawn question shorten the page.
        let posted = question::Column::Posted.into_expr();
        let body = issue_comment::Column::Body.into_expr();
        let same = if db.get_database_backend() == DbBackend::MySql {
            sea_query::Expr::expr(crate::exact::bytes(posted)).eq(crate::exact::bytes(body))
        } else {
            sea_query::Expr::expr(posted).eq(body)
        };
        let questions = question::Entity::find()
            .select_only()
            .column(question::Column::CommentId)
            .filter(question::Column::CommentId.is_in(only.comments.iter().copied()))
            .filter(same)
            .into_query();
        query = query.filter(
            Condition::any()
                .add(
                    Condition::all()
                        .add(issue_comment::Column::AuthorId.is_in(only.authors.iter().copied()))
                        .add(issue_comment::Column::OriginalAuthor.is_null()),
                )
                .add(issue_comment::Column::Id.in_subquery(questions)),
        );
    }
    query = query
        .order_by_asc(issue_comment::Column::CreatedAt)
        .order_by_asc(issue_comment::Column::Id);
    if let Some((offset, limit)) = page {
        query = query.offset(offset).limit(limit);
    }
    query
        .all(db)
        .await
        .context("db: list a page of issue comments")
}

/// Create a new comment.
pub async fn create(db: &impl ConnectionTrait, model: ActiveModel) -> Result<Comment> {
    model.insert(db).await.context("db: create issue comment")
}

/// Replace a comment's body, stamping `updated_at` — the edit marker readers
/// show. `None` when the row is gone.
pub async fn update_body(db: &DatabaseConnection, id: i64, body: &str) -> Result<Option<Comment>> {
    let updated = CommentEntity::update_many()
        .col_expr(issue_comment::Column::Body, sea_query::Expr::value(body))
        .col_expr(
            issue_comment::Column::UpdatedAt,
            sea_query::Expr::value(chrono::Utc::now()),
        )
        .filter(issue_comment::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: edit issue comment")?;
    if updated.rows_affected == 0 {
        return Ok(None);
    }
    find_by_id(db, id).await
}

/// Delete a comment. Returns the keys of the files its attachments leave in the
/// blob storage, or `None` when the comment was already gone.
pub async fn delete_with_attachments(
    db: &DatabaseConnection,
    id: i64,
) -> Result<Option<Vec<String>>> {
    crate::contention::retry_transaction("delete issue comment", || async move {
        let txn = db.begin().await.context("db: begin comment delete")?;
        let comment = CommentEntity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await
            .context("db: lock issue comment")?;
        if comment.is_none() {
            return Ok(None);
        }
        let blob_keys = crate::ops::attachment_ops::delete_all(
            &txn,
            &[(crate::entities::attachment::Column::IssueCommentId, &[id])],
        )
        .await?;
        CommentEntity::delete_by_id(id)
            .exec(&txn)
            .await
            .context("db: delete issue comment")?;
        txn.commit().await.context("db: commit comment delete")?;
        Ok(Some(blob_keys))
    })
    .await
}

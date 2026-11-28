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

/// `issue_id`'s comments in the order [`list_by_issue`] gives — all of them,
/// or the page `page` names as `(offset, limit)`, cut by the database.
///
/// With `local_authors`, only comments written here by one of those accounts
/// — none imported from another platform — and the page is cut after that
/// filter, so a short page means the end even for a reader who sees fewer.
///
/// The two halves of a page travel together: an `OFFSET` without a `LIMIT`
/// is a syntax error on SQLite.
pub async fn list_page_by_issue(
    db: &DatabaseConnection,
    issue_id: i64,
    local_authors: Option<&[i64]>,
    page: Option<(u64, u64)>,
) -> Result<Vec<Comment>> {
    let mut query = CommentEntity::find().filter(issue_comment::Column::IssueId.eq(issue_id));
    if let Some(authors) = local_authors {
        query = query
            .filter(issue_comment::Column::AuthorId.is_in(authors.iter().copied()))
            .filter(issue_comment::Column::OriginalAuthor.is_null());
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
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<Comment> {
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

/// Delete a comment. `false` when it was already gone.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let deleted = CommentEntity::delete_by_id(id)
        .exec(db)
        .await
        .context("db: delete issue comment")?;
    Ok(deleted.rows_affected == 1)
}

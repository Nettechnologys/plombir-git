//! Database operations for the reactions to comments.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sea_orm::sea_query::{Alias, Expr, Order, Query};
use sea_orm::*;

use crate::entities::comment_reaction::{
    self, ActiveModel, Column, Entity as ReactionEntity, Model as Reaction,
};
use crate::entities::user;
use crate::ops::comment_kind::{CommentKind, COMMENTS_PER_QUERY};

/// How many people the summary of a reaction names.
pub const NAMED_PEOPLE: usize = 10;

/// How often [`add`] looks again after somebody else's change came between its
/// two statements. Each time takes another add or removal of the same reaction
/// by the same person at that very moment.
const ADD_ATTEMPTS: usize = 10;

fn comment_column(kind: CommentKind) -> Column {
    match kind {
        CommentKind::Issue => Column::IssueCommentId,
        CommentKind::Review => Column::ReviewCommentId,
    }
}

/// Everybody who gave one reaction to a comment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Summary {
    pub content: String,
    pub count: i64,
    /// The first [`NAMED_PEOPLE`] of them, in the order they reacted.
    pub users: Vec<String>,
    /// The reaction of the reader the summary was made for, when it is among
    /// these.
    pub own_id: Option<i64>,
}

/// What became of an [`add`].
#[derive(Clone, Debug, PartialEq)]
pub enum Added {
    New(Reaction),
    /// It was there already, and is as it was.
    Before(Reaction),
    /// The comment, or the account, is gone.
    NothingToReactTo,
}

/// React to a comment. One that is there already is left alone, also when
/// both were sent at once.
pub async fn add(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment_id: i64,
    user_id: i64,
    content: &str,
) -> Result<Added> {
    for _ in 0..ADD_ATTEMPTS {
        let known = ReactionEntity::find()
            .filter(comment_column(kind).eq(comment_id))
            .filter(Column::UserId.eq(user_id))
            .filter(Column::Content.eq(content))
            .one(db)
            .await
            .context("db: look for a reaction")?;
        if let Some(known) = known {
            return Ok(Added::Before(known));
        }
        let (issue_comment_id, review_comment_id) = match kind {
            CommentKind::Issue => (Some(comment_id), None),
            CommentKind::Review => (None, Some(comment_id)),
        };
        let inserted = crate::contention::retry_transaction("add a reaction", || async move {
            ActiveModel {
                id: NotSet,
                issue_comment_id: Set(issue_comment_id),
                review_comment_id: Set(review_comment_id),
                user_id: Set(user_id),
                content: Set(content.to_owned()),
                created_at: Set(chrono::Utc::now()),
            }
            .insert(db)
            .await
            .context("db: insert a reaction")
        })
        .await;
        match inserted {
            Ok(reaction) => return Ok(Added::New(reaction)),
            // The same request, sent twice at once: the other one was first.
            Err(error) if crate::is_unique_violation_anyhow(&error) => {}
            Err(error) if is_foreign_key_violation(&error) => return Ok(Added::NothingToReactTo),
            Err(error) => return Err(error),
        }
    }
    anyhow::bail!("the reaction was added and removed all the while it was being added")
}

fn is_foreign_key_violation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<DbErr>().and_then(DbErr::sql_err),
            Some(SqlErr::ForeignKeyConstraintViolation(_))
        )
    })
}

/// Take the reaction `id` back. `false` when `user_id` has no such reaction on
/// this comment.
pub async fn remove(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment_id: i64,
    user_id: i64,
    id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("remove a reaction", || async move {
        let removed = ReactionEntity::delete_many()
            .filter(Column::Id.eq(id))
            .filter(comment_column(kind).eq(comment_id))
            .filter(Column::UserId.eq(user_id))
            .exec(db)
            .await
            .context("db: delete a reaction")?;
        Ok(removed.rows_affected > 0)
    })
    .await
}

/// The reactions to one comment in the order they were given: a page of
/// `(offset, limit)` of all of them, or of those with `content`.
pub async fn list(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment_id: i64,
    content: Option<&str>,
    (offset, limit): (u64, u64),
) -> Result<Vec<Reaction>> {
    let mut query = ReactionEntity::find()
        .filter(comment_column(kind).eq(comment_id))
        .order_by_asc(Column::Id)
        .offset(offset)
        .limit(limit);
    if let Some(content) = content {
        query = query.filter(Column::Content.eq(content));
    }
    query
        .all(db)
        .await
        .context("db: list the reactions to a comment")
}

/// The reactions to each of `comment_ids`, summed up for `reader`. A comment
/// nobody reacted to is not in the answer.
///
/// The database counts, and sends no more than [`NAMED_PEOPLE`] rows and the
/// reader's own for a reaction, however many people gave it.
pub async fn summaries(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment_ids: &[i64],
    reader: Option<i64>,
) -> Result<HashMap<i64, Vec<Summary>>> {
    let mut found: HashMap<i64, Vec<Summary>> = HashMap::new();
    for ids in comment_ids.chunks(COMMENTS_PER_QUERY) {
        for row in db
            .query_all_raw(
                db.get_database_backend()
                    .build(&summary_rows(kind, ids, reader)),
            )
            .await
            .context("db: sum up the reactions to comments")?
        {
            let id: i64 = row.try_get("", "id")?;
            let comment: i64 = row.try_get("", "comment_id")?;
            let content: String = row.try_get("", "content")?;
            let user_id: i64 = row.try_get("", "user_id")?;
            let of_comment = found.entry(comment).or_default();
            let at = match of_comment.iter().position(|known| known.content == content) {
                Some(at) => at,
                None => {
                    of_comment.push(Summary {
                        content,
                        count: row.try_get("", "given")?,
                        users: Vec::new(),
                        own_id: None,
                    });
                    of_comment.len() - 1
                }
            };
            let summary = &mut of_comment[at];
            if summary.users.len() < NAMED_PEOPLE {
                summary.users.push(row.try_get("", "username")?);
            }
            if reader == Some(user_id) {
                summary.own_id = Some(id);
            }
        }
    }
    Ok(found)
}

fn summary_rows(
    kind: CommentKind,
    comment_ids: &[i64],
    reader: Option<i64>,
) -> sea_query::SelectStatement {
    let comment = comment_column(kind);
    // Written out: the query builder has no window frames for an aggregate.
    let each = format!("PARTITION BY {}, content", comment.to_string());
    let ranked = Alias::new("ranked");
    let place = Alias::new("place");
    let of_ranked = |column: &str| (ranked.clone(), Alias::new(column));

    let mut rows = Query::select();
    rows.columns([Column::Id, Column::UserId, Column::Content])
        .expr_as(Expr::col(comment), Alias::new("comment_id"))
        .expr_as(
            Expr::cust(format!("ROW_NUMBER() OVER ({each} ORDER BY id)")),
            place.clone(),
        )
        .expr_as(
            Expr::cust(format!("COUNT(*) OVER ({each})")),
            Alias::new("given"),
        )
        .from(comment_reaction::Entity)
        .and_where(comment.is_in(comment_ids.iter().copied()));

    let mut shown = Expr::col((ranked.clone(), place)).lte(NAMED_PEOPLE as i64);
    if let Some(reader) = reader {
        shown = shown.or(Expr::col(of_ranked("user_id")).eq(reader));
    }
    // `place` stays inside: MySQL gives it an unsigned type.
    let mut page = Query::select();
    page.columns(["id", "comment_id", "content", "user_id", "given"].map(of_ranked))
        .column((user::Entity, user::Column::Username))
        .from_subquery(rows, ranked.clone())
        .inner_join(
            user::Entity,
            Expr::col((user::Entity, user::Column::Id)).equals(of_ranked("user_id")),
        )
        .and_where(shown)
        .order_by(of_ranked("id"), Order::Asc);
    page
}

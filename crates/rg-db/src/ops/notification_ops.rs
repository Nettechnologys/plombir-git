//! Database operations for notifications.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::notification;
use crate::exact;

/// Create a notification.
pub async fn create_notification(
    db: &DatabaseConnection,
    user_id: i64,
    event_type: &str,
    title: &str,
    body: Option<&str>,
    repo_id: Option<i64>,
) -> Result<notification::Model> {
    let model = notification::ActiveModel {
        user_id: Set(user_id),
        event_type: Set(event_type.to_string()),
        title: Set(title.to_string()),
        body: Set(body.map(|s| s.to_string())),
        repo_id: Set(repo_id),
        is_read: Set(false),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    model.insert(db).await.context("db: create notification")
}

/// Create a notification that opens `link`, a path inside the instance.
pub async fn create_linked_notification(
    db: &DatabaseConnection,
    user_id: i64,
    event_type: &str,
    title: &str,
    repo_id: Option<i64>,
    link: Option<&str>,
) -> Result<notification::Model> {
    let model = notification::ActiveModel {
        user_id: Set(user_id),
        event_type: Set(event_type.to_string()),
        title: Set(title.to_string()),
        repo_id: Set(repo_id),
        link: Set(link.map(str::to_string)),
        is_read: Set(false),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    model
        .insert(db)
        .await
        .context("db: create linked notification")
}

/// Create the same notification for every user in `user_ids`, in one statement.
///
/// The watch fan-out delivers one event to a page of up to 500 subscribers.
/// Inserting them one autocommit at a time took SQLite's write lock 500 times
/// for one event, and every other writer on the instance queued behind each of
/// them. One multi-row `INSERT` is one write — and it is atomic, so a failure
/// leaves the page undelivered rather than half delivered. The caller bounds
/// the page: seven bound values per row, and SQLite's parameter ceiling is
/// 32 766.
///
/// Returns how many rows were written.
pub async fn create_notifications(
    db: &DatabaseConnection,
    user_ids: &[i64],
    event_type: &str,
    title: &str,
    body: Option<&str>,
    repo_id: Option<i64>,
) -> Result<u64> {
    if user_ids.is_empty() {
        return Ok(0);
    }
    let now = chrono::Utc::now();
    let rows = user_ids.iter().map(|user_id| notification::ActiveModel {
        user_id: Set(*user_id),
        event_type: Set(event_type.to_string()),
        title: Set(title.to_string()),
        body: Set(body.map(|s| s.to_string())),
        repo_id: Set(repo_id),
        is_read: Set(false),
        created_at: Set(now),
        ..Default::default()
    });
    notification::Entity::insert_many(rows)
        .exec_without_returning(db)
        .await
        .context("db: create notifications")
}

/// Paginated list of notifications for a user. Returns (data, total).
///
/// Ordered by `created_at` **and** `id`: the timestamp alone leaves ties for
/// the engine to resolve however it scans, and a `LIMIT/OFFSET` walk over an
/// order that may change between two requests hands the same notification out
/// twice while the one beside it is never delivered.
pub async fn list_notifications_paginated(
    db: &DatabaseConnection,
    user_id: i64,
    unread_only: bool,
    offset: u64,
    limit: u64,
) -> Result<(Vec<notification::Model>, i64)> {
    let query = page_query(user_id, unread_only);

    let total = query
        .clone()
        .count(db)
        .await
        .context("db: count notifications")? as i64;
    let notifications = query
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list notifications (paginated)")?;

    Ok((notifications, total))
}

/// The ordered selection [`list_notifications_paginated`] cuts a page from,
/// kept apart so `query_plan_tests` explains the statement the server sends.
pub(crate) fn page_query(user_id: i64, unread_only: bool) -> Select<notification::Entity> {
    let mut base = notification::Entity::find().filter(notification::Column::UserId.eq(user_id));
    if unread_only {
        base = base.filter(notification::Column::IsRead.eq(false));
    }
    base.order_by_desc(notification::Column::CreatedAt)
        .order_by_desc(notification::Column::Id)
}

/// Mark a notification as read for its owning user.
///
/// Returns `false` when this user has no notification with that id — the row
/// belongs to somebody else, or never existed. That distinction is the caller's
/// to name: `rg-db` sits below `rg-core`, so it cannot build the
/// `rg_core::error::NotFound` marker the HTTP layer classifies on, and an
/// `anyhow!("… not found")` here would be indistinguishable from a failed query
/// by the time it reached a handler.
pub async fn mark_notification_read_for_user(
    db: &DatabaseConnection,
    id: i64,
    user_id: i64,
) -> Result<bool> {
    let result = notification::Entity::update_many()
        .col_expr(notification::Column::IsRead, Expr::value(true))
        .filter(notification::Column::Id.eq(id))
        .filter(notification::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .context("db: mark notification read")?;
    match result.rows_affected {
        1 => Ok(true),
        // MySQL reports zero changed rows when the notification was already
        // read. Re-read the same scoped identity so that no-op and a winning
        // DELETE remain distinct without relying on backend settings.
        0 => Ok(notification::Entity::find()
            .filter(notification::Column::Id.eq(id))
            .filter(notification::Column::UserId.eq(user_id))
            .one(db)
            .await
            .context("db: find notification after no-op read update")?
            .is_some()),
        rows => anyhow::bail!(
            "db: notification read update affected {rows} rows for id {id} and user {user_id}"
        ),
    }
}

/// Mark all notifications as read for a user.
pub async fn mark_all_read(db: &DatabaseConnection, user_id: i64) -> Result<u64> {
    let result = notification::Entity::update_many()
        .col_expr(notification::Column::IsRead, Expr::value(true))
        .filter(notification::Column::UserId.eq(user_id))
        .filter(notification::Column::IsRead.eq(false))
        .exec(db)
        .await
        .context("db: mark all notifications read")?;

    Ok(result.rows_affected)
}

/// Get unread notification count for a user.
pub async fn unread_count(db: &DatabaseConnection, user_id: i64) -> Result<u64> {
    let count = notification::Entity::find()
        .filter(notification::Column::UserId.eq(user_id))
        .filter(notification::Column::IsRead.eq(false))
        .count(db)
        .await
        .context("db: unread notification count")?;

    Ok(count)
}

/// Delete a notification for its owning user.
/// Returns `false` when this user has no notification with that id — see
/// [`mark_notification_read_for_user`] for why the absence is reported as a
/// value rather than as an error.
pub async fn delete_notification_for_user(
    db: &DatabaseConnection,
    id: i64,
    user_id: i64,
) -> Result<bool> {
    let Some(model) = notification::Entity::find()
        .filter(notification::Column::Id.eq(id))
        .filter(notification::Column::UserId.eq(user_id))
        .one(db)
        .await
        .context("db: find notification for user delete")?
    else {
        return Ok(false);
    };

    model.delete(db).await.context("db: delete notification")?;
    Ok(true)
}

// ── Thread notifications (card_349c2b6a0d7c) ─────────────────────────────

/// What one recipient is told about an issue or a pull request.
pub struct ThreadNotification<'a> {
    pub user_id: i64,
    pub repo_id: i64,
    pub subject_type: &'a str,
    pub subject_id: i64,
    pub reason: &'a str,
    pub title: &'a str,
    pub body: Option<&'a str>,
    pub link: &'a str,
    /// Owe the recipient a mail for this row.
    pub email: bool,
}

/// The newest unread notification about this subject for each of `user_ids`,
/// keyed by recipient — one query for a page of a thread's recipients.
///
/// The thread fan-out used to ask this once per recipient, which on a thread
/// with a hundred subscribers was a hundred queries for every comment
/// (card_ae49267ffd93). The caller bounds the page.
pub async fn find_unread_for_subject_among(
    db: &impl ConnectionTrait,
    user_ids: &[i64],
    subject_type: &str,
    subject_id: i64,
) -> Result<std::collections::HashMap<i64, notification::Model>> {
    let mut newest = std::collections::HashMap::new();
    if user_ids.is_empty() {
        return Ok(newest);
    }
    let rows = notification::Entity::find()
        .filter(notification::Column::UserId.is_in(user_ids.iter().copied()))
        .filter(notification::Column::SubjectType.eq(subject_type))
        .filter(notification::Column::SubjectId.eq(subject_id))
        .filter(notification::Column::IsRead.eq(false))
        .order_by_desc(notification::Column::Id)
        .all(db)
        .await
        .context("db: find unread notifications for subject")?;
    for row in rows {
        newest.entry(row.user_id).or_insert(row);
    }
    Ok(newest)
}

/// Insert a page of thread notifications in one statement.
///
/// One multi-row `INSERT` is one write, where a row at a time took SQLite's
/// write lock once per recipient. Fourteen bound values per row: the caller
/// bounds the page well inside SQLite's 32 766 and PostgreSQL's 65 535.
pub async fn create_for_subjects(
    db: &impl ConnectionTrait,
    notes: &[ThreadNotification<'_>],
) -> Result<u64> {
    if notes.is_empty() {
        return Ok(0);
    }
    let now = chrono::Utc::now();
    let rows = notes.iter().map(|note| notification::ActiveModel {
        user_id: Set(note.user_id),
        event_type: Set(note.subject_type.to_string()),
        title: Set(note.title.to_string()),
        body: Set(note.body.map(str::to_string)),
        repo_id: Set(Some(note.repo_id)),
        is_read: Set(false),
        created_at: Set(now),
        reason: Set(Some(note.reason.to_string())),
        subject_type: Set(Some(note.subject_type.to_string())),
        subject_id: Set(Some(note.subject_id)),
        link: Set(Some(note.link.to_string())),
        updated_at: Set(Some(now)),
        email_pending: Set(note.email),
        ..Default::default()
    });
    notification::Entity::insert_many(rows)
        .exec_without_returning(db)
        .await
        .context("db: create thread notifications")
}

/// Fold a later event into the unread rows `ids`: they move to the top of the
/// inbox with the newest title and body. Every row gets the same text, so the
/// caller groups recipients by what the event says to them; `note.user_id` is
/// not read. `reason` replaces the stored one only when given — the caller
/// keeps the stronger of the two. A pending mail stays pending; one more is
/// owed only when `note.email` says so.
///
/// Returns how many rows were updated. A row read between the caller's lookup
/// and this statement is left alone, so the count can fall short of
/// `ids.len()`; [`read_among`] names whose rows those were.
pub async fn fold_many(
    db: &impl ConnectionTrait,
    ids: &[i64],
    note: &ThreadNotification<'_>,
    reason: Option<&str>,
) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let now = chrono::Utc::now();
    let mut update = notification::Entity::update_many()
        .col_expr(notification::Column::Title, Expr::value(note.title))
        .col_expr(
            notification::Column::Body,
            Expr::value(note.body.map(str::to_string)),
        )
        .col_expr(notification::Column::Link, Expr::value(note.link))
        .col_expr(notification::Column::CreatedAt, Expr::value(now))
        .col_expr(notification::Column::UpdatedAt, Expr::value(now));
    if let Some(reason) = reason {
        update = update.col_expr(notification::Column::Reason, Expr::value(reason));
    }
    if note.email {
        update = update.col_expr(notification::Column::EmailPending, Expr::value(true));
    }
    let result = update
        .filter(notification::Column::Id.is_in(ids.iter().copied()))
        .filter(notification::Column::IsRead.eq(false))
        .exec(db)
        .await
        .context("db: fold event into notifications")?;
    Ok(result.rows_affected)
}

/// The recipients whose rows among `ids` have been read.
pub async fn read_among(db: &impl ConnectionTrait, ids: &[i64]) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    notification::Entity::find()
        .select_only()
        .column(notification::Column::UserId)
        .filter(notification::Column::Id.is_in(ids.iter().copied()))
        .filter(notification::Column::IsRead.eq(true))
        .into_tuple()
        .all(db)
        .await
        .context("db: find read notifications")
}

/// Rows the mail dispatcher still owes a message for, grouped by recipient.
pub async fn list_email_pending(
    db: &DatabaseConnection,
    limit: u64,
) -> Result<Vec<notification::Model>> {
    notification::Entity::find()
        .filter(notification::Column::EmailPending.eq(true))
        .order_by_asc(notification::Column::UserId)
        .order_by_asc(notification::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .context("db: list notifications owed a mail")
}

/// Clear only the source versions the dispatcher dealt with. A concurrent fold
/// must retain its pending marker, including on second-precision SQL backends.
pub async fn clear_email_pending(
    db: &impl ConnectionTrait,
    notes: &[notification::Model],
) -> Result<u64> {
    let backend = db.get_database_backend();
    let mut cleared = 0;
    for note in notes {
        let version = match note.updated_at {
            Some(at) => notification::Column::UpdatedAt.eq(at),
            None => notification::Column::UpdatedAt.is_null(),
        };
        let mut update = notification::Entity::update_many()
            .col_expr(notification::Column::EmailPending, Expr::value(false))
            .filter(notification::Column::Id.eq(note.id))
            .filter(version)
            .filter(exact::eq(backend, notification::Column::Title, &note.title));
        update = update.filter(match &note.reason {
            Some(reason) => notification::Column::Reason.eq(reason.clone()),
            None => notification::Column::Reason.is_null(),
        });
        update = update.filter(match &note.body {
            Some(body) => exact::eq(backend, notification::Column::Body, body),
            None => Condition::all().add(notification::Column::Body.is_null()),
        });
        cleared += update
            .exec(db)
            .await
            .context("db: clear pending notification source")?
            .rows_affected;
    }
    Ok(cleared)
}

/// Rows one statement of [`delete_for_subject`] deletes.
const SUBJECT_BATCH: usize = 500;

/// Remove every notification about a subject — the issue is gone.
///
/// The ids first, then a delete by key. No index begins with the subject, and a
/// delete that has to look at every row locks every row on MySQL: nobody would
/// be notified of anything, or could mark anything read, until it is through.
pub async fn delete_for_subject(
    db: &DatabaseConnection,
    subject_type: &str,
    subject_id: i64,
) -> Result<u64> {
    let about: Vec<i64> = notification::Entity::find()
        .select_only()
        .column(notification::Column::Id)
        .filter(notification::Column::SubjectType.eq(subject_type))
        .filter(notification::Column::SubjectId.eq(subject_id))
        .order_by_asc(notification::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find notifications for subject")?;
    let mut deleted = 0;
    for ids in about.chunks(SUBJECT_BATCH) {
        deleted += notification::Entity::delete_many()
            .filter(notification::Column::Id.is_in(ids.iter().copied()))
            .exec(db)
            .await
            .context("db: delete notifications for subject")?
            .rows_affected;
    }
    Ok(deleted)
}

/// Delete up to `limit` notifications nobody needs any more, oldest first, and
/// return how many went.
///
/// "Nobody needs" is two ages, because the two states mean different things:
///
/// - a **read** notification has done its job; it stays visible in the "all"
///   tab until `read_before`, and then goes;
/// - an **unread** one may still be the only record of something its recipient
///   has not seen, so it is kept much longer (`unread_before`) — but not
///   forever: an abandoned account or a bot that never reads would otherwise
///   accumulate rows for as long as the instance lives.
///
/// A row the mail dispatcher still owes a message for (`email_pending`) is
/// never deleted, whatever its age: deleting it would silently cancel a mail
/// the recipient asked for. Age is the later of `created_at` and `updated_at`,
/// since a thread row that a new event folded into yesterday is yesterday's
/// news, not last year's.
///
/// The sweep's batch: ids first, then a delete by key — see
/// [`crate::ops::webhook_ops::delete_deliveries_before`]. The caller bounds
/// `limit`.
pub async fn delete_stale(
    db_read: &DatabaseConnection,
    db_write: &DatabaseConnection,
    read_before: chrono::DateTime<chrono::Utc>,
    unread_before: chrono::DateTime<chrono::Utc>,
    limit: u64,
) -> Result<u64> {
    use notification::Column;
    let older_than = |cutoff: chrono::DateTime<chrono::Utc>| {
        Condition::all().add(Column::CreatedAt.lt(cutoff)).add(
            Condition::any()
                .add(Column::UpdatedAt.is_null())
                .add(Column::UpdatedAt.lt(cutoff)),
        )
    };
    let stale = || {
        Condition::all().add(Column::EmailPending.eq(false)).add(
            Condition::any()
                .add(
                    Condition::all()
                        .add(Column::IsRead.eq(true))
                        .add(older_than(read_before)),
                )
                .add(
                    Condition::all()
                        .add(Column::IsRead.eq(false))
                        .add(older_than(unread_before)),
                ),
        )
    };
    let ids: Vec<i64> = notification::Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(stale())
        .order_by_asc(Column::CreatedAt)
        .order_by_asc(Column::Id)
        .limit(limit)
        .into_tuple()
        .all(db_read)
        .await
        .context("db: list stale notifications")?;
    if ids.is_empty() {
        return Ok(0);
    }
    let result = notification::Entity::delete_many()
        .filter(Column::Id.is_in(ids))
        // Re-checked at delete time: a row read for this batch may have been
        // folded into by a new event, or picked up a pending mail, since.
        .filter(stale())
        .exec(db_write)
        .await
        .context("db: delete stale notifications")?;
    Ok(result.rows_affected)
}

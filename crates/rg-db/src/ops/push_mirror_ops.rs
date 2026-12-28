//! Push mirror database operations.
//!
//! The rows are written from three places that do not know about each other —
//! the settings API, the post-push hooks and the background pass — so every
//! write that decides something is a single conditional `UPDATE` rather than a
//! read followed by a write.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::sea_query::{Expr, Func};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select,
};

use super::bounded_sync_error;
use crate::entities::push_mirror::{ActiveModel, Column, Entity, Model};
use crate::entities::repository;
use crate::far_date::FarDate;

/// How long a pass that says nothing may hold a mirror before another may take it
/// over. One that goes on renews its lease ([`renew_lease`]), so a lease this old
/// belongs to a process that died mid-pass.
pub const SYNC_LEASE_STALE_AFTER: chrono::Duration = chrono::Duration::hours(6);

/// The `next_sync_at` that makes a mirror due right away.
///
/// A second in the past, not `now`: a server may round a moment up, or its clock
/// be a little behind that of the next one, and the wake-up that follows a push
/// then lists nothing and the push waits for the next tick.
pub fn due_now() -> FarDate {
    (Utc::now() - chrono::Duration::seconds(1)).into()
}

/// Add a push mirror. Whoever it names as its author has to administer the
/// repository when it is written ([`super::administration_ops`]).
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<Model> {
    crate::contention::retry_transaction("create a push mirror", || create_once(db, model.clone()))
        .await
}

async fn create_once(db: &DatabaseConnection, model: ActiveModel) -> Result<Model> {
    let by = model.created_by_id.clone().take().flatten();
    let repo_id = *model.repo_id.as_ref();
    let transaction = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
    let created = model.insert(&transaction).await?;
    super::security_notification_ops::repo_event(
        &transaction,
        created.repo_id,
        crate::notification::Event::MirrorChanged,
        "push_mirror_created",
        &[],
    )
    .await?;
    transaction.commit().await?;
    Ok(created)
}

/// A repository's push mirrors, oldest first.
pub async fn list_for_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<Model>> {
    Entity::find()
        .filter(Column::RepoId.eq(repo_id))
        .order_by_asc(Column::Id)
        .all(db)
        .await
        .context("db: list push mirrors")
}

pub async fn count_for_repo(db: &DatabaseConnection, repo_id: i64) -> Result<u64> {
    Entity::find()
        .filter(Column::RepoId.eq(repo_id))
        .count(db)
        .await
        .context("db: count push mirrors")
}

/// One push mirror, only if it belongs to `repo_id` — the id comes from a URL
/// under that repository, and another repository's row is not there.
pub async fn find_for_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    id: i64,
) -> Result<Option<Model>> {
    Entity::find_by_id(id)
        .filter(Column::RepoId.eq(repo_id))
        .one(db)
        .await
        .context("db: find push mirror")
}

/// Change a push mirror for `by`, an administrator of its repository.
pub async fn update(db: &DatabaseConnection, by: Option<i64>, model: ActiveModel) -> Result<Model> {
    crate::contention::retry_transaction("update a push mirror", || {
        update_once(db, by, model.clone())
    })
    .await
}

async fn update_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: ActiveModel,
) -> Result<Model> {
    let transaction =
        super::administration_ops::begin_in_repository(db, *model.repo_id.as_ref(), by).await?;
    let id = *model.id.as_ref();
    Entity::update_many()
        .col_expr(Column::UpdatedAt, Expr::col(Column::UpdatedAt).into())
        .filter(Column::Id.eq(id))
        .exec(&transaction)
        .await?;
    let previous = Entity::find_by_id(id).one(&transaction).await?;
    let updated = model.update(&transaction).await?;
    if previous.is_none_or(|old| {
        old.url != updated.url
            || old.username != updated.username
            || old.password_encrypted != updated.password_encrypted
            || old.force != updated.force
            || old.enabled != updated.enabled
            || old.sync_interval_seconds != updated.sync_interval_seconds
            || old.sync_on_commit != updated.sync_on_commit
    }) {
        super::security_notification_ops::repo_event(
            &transaction,
            updated.repo_id,
            crate::notification::Event::MirrorChanged,
            "push_mirror_updated",
            &[],
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(updated)
}

/// Delete one push mirror of `repo_id` for `by`, an administrator of it. `false` when there was none.
pub async fn delete_for_repo(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("delete a push mirror", || {
        delete_for_repo_once(db, by, repo_id, id)
    })
    .await
}

async fn delete_for_repo_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    id: i64,
) -> Result<bool> {
    let transaction = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
    let deleted = delete_in(&transaction, repo_id, id).await?;
    transaction.commit().await?;
    Ok(deleted)
}

/// [`delete_for_repo`] as a step of the caller's transaction.
pub async fn delete_in(txn: &impl ConnectionTrait, repo_id: i64, id: i64) -> Result<bool> {
    let deleted = Entity::delete_many()
        .filter(Column::Id.eq(id))
        .filter(Column::RepoId.eq(repo_id))
        .exec(txn)
        .await
        .context("db: delete push mirror")?;
    if deleted.rows_affected == 0 {
        return Ok(false);
    }
    super::security_notification_ops::repo_event(
        txn,
        repo_id,
        crate::notification::Event::MirrorChanged,
        "push_mirror_deleted",
        &[],
    )
    .await?;
    Ok(true)
}

/// Record that `repo_id`'s refs moved: every enabled push mirror now has
/// something to send. Mirrors that sync on commit become due at once, unless
/// they wait because their remote ran into a time limit; the others keep their
/// interval. Returns how many mirrors were marked.
pub async fn mark_ref_moved(db: &DatabaseConnection, repo_id: i64) -> Result<u64> {
    let now = Utc::now();
    let marked = Entity::update_many()
        .col_expr(
            Column::PendingSince,
            Func::coalesce([Expr::col(Column::PendingSince).into(), Expr::value(now)]).into(),
        )
        .col_expr(
            Column::PendingRevision,
            Expr::col(Column::PendingRevision).add(1),
        )
        .col_expr(
            Column::NextSyncAt,
            Expr::case(
                Expr::col(Column::SyncOnCommit)
                    .eq(true)
                    .and(Expr::col(Column::TimedOutPasses).eq(0)),
                Expr::value(due_now()),
            )
            .finally(Expr::col(Column::NextSyncAt))
            .into(),
        )
        .filter(Column::RepoId.eq(repo_id))
        .filter(Column::Enabled.eq(true))
        .exec(db)
        .await
        .context("db: mark push mirrors behind")?;
    Ok(marked.rows_affected)
}

/// Make one push mirror due now ("Sync now"). `false` when it is not there or
/// switched off.
pub async fn request_sync(db: &DatabaseConnection, repo_id: i64, id: i64) -> Result<bool> {
    let requested = Entity::update_many()
        .col_expr(Column::NextSyncAt, Expr::value(due_now()))
        .filter(Column::Id.eq(id))
        .filter(Column::RepoId.eq(repo_id))
        .filter(Column::Enabled.eq(true))
        .exec(db)
        .await
        .context("db: request a push mirror sync")?;
    Ok(requested.rows_affected > 0)
}

/// Enabled push mirrors whose time has come, earliest first, of repositories
/// that are not deleted and whose owner is not disabled. One that a pass is at is
/// not among them.
pub async fn list_due(db: &DatabaseConnection, limit: u64) -> Result<Vec<Model>> {
    due()
        .order_by_asc(Column::NextSyncAt)
        .limit(limit)
        .all(db)
        .await
        .context("db: list due push mirrors")
}

/// The mirror as it is now, when it is among [`list_due`] still.
pub async fn still_due(db: &DatabaseConnection, id: i64) -> Result<Option<Model>> {
    due()
        .filter(Column::Id.eq(id))
        .one(db)
        .await
        .context("db: look again at a due push mirror")
}

fn due() -> Select<Entity> {
    let now = Utc::now();
    Entity::find()
        .inner_join(repository::Entity)
        .filter(repository::Column::DeletedAt.is_null())
        .filter(super::repo_ops::acts_by_itself())
        .filter(Column::Enabled.eq(true))
        .filter(Column::NextSyncAt.lte(now))
        .filter(
            Column::LeaseToken
                .is_null()
                .or(Column::LeaseAcquiredAt.lt(now - SYNC_LEASE_STALE_AFTER)),
        )
}

/// Whether a pass is at `mirror`, as [`list_due`] sees it.
pub fn is_syncing(mirror: &Model) -> bool {
    mirror.lease_token.is_some()
        && mirror
            .lease_acquired_at
            .is_none_or(|since| since >= Utc::now() - SYNC_LEASE_STALE_AFTER)
}

/// Take the lease for one pass. `false` when another pass holds a fresh one or
/// the mirror was switched off or deleted since it was listed.
pub async fn acquire_lease(db: &DatabaseConnection, id: i64, token: &str) -> Result<bool> {
    let now = Utc::now();
    let taken = Entity::update_many()
        .col_expr(Column::LeaseToken, Expr::value(token))
        .col_expr(Column::LeaseAcquiredAt, Expr::value(now))
        .filter(Column::Id.eq(id))
        .filter(Column::Enabled.eq(true))
        .filter(
            Column::LeaseToken
                .is_null()
                .or(Column::LeaseAcquiredAt.lt(now - SYNC_LEASE_STALE_AFTER)),
        )
        .exec(db)
        .await
        .context("db: take a push mirror lease")?;
    Ok(taken.rows_affected > 0)
}

/// Say that the pass which holds the lease as `token` goes on. `false` when it has
/// lost it.
pub async fn renew_lease(db: &DatabaseConnection, id: i64, token: &str) -> Result<bool> {
    let renewed = Entity::update_many()
        .col_expr(Column::LeaseAcquiredAt, Expr::value(Utc::now()))
        .filter(Column::Id.eq(id))
        .filter(Column::LeaseToken.eq(token))
        .exec(db)
        .await
        .context("db: renew a push mirror lease")?;
    Ok(renewed.rows_affected > 0)
}

/// Give the lease back without a word on how the pass went: it did not come to
/// an end. The mirror stays as due as it was. Returns whether `token` held it.
pub async fn release_lease(db: &DatabaseConnection, id: i64, token: &str) -> Result<bool> {
    let released = Entity::update_many()
        .col_expr(Column::LeaseToken, Expr::value(Option::<String>::None))
        .col_expr(
            Column::LeaseAcquiredAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(Column::Id.eq(id))
        .filter(Column::LeaseToken.eq(token))
        .exec(db)
        .await
        .context("db: release a push mirror lease")?;
    Ok(released.rows_affected > 0)
}

/// A pass reached the remote. Clears `pending_since` only if no ref moved
/// since the pass read `started_revision`; a move during the pass keeps the
/// mirror behind and — when it syncs on commit — due again right away.
/// `next_sync_at` is the interval's next turn, `None` for a mirror without
/// an interval.
pub async fn record_success(
    db: &DatabaseConnection,
    id: i64,
    token: &str,
    started_revision: i64,
    next_sync_at: Option<chrono::DateTime<Utc>>,
) -> Result<bool> {
    let now = Utc::now();
    let caught_up = Expr::col(Column::PendingRevision).eq(started_revision);
    let recorded = Entity::update_many()
        .col_expr(Column::LastSyncAt, Expr::value(now))
        .col_expr(Column::LastSuccessAt, Expr::value(now))
        .col_expr(Column::LastSyncError, Expr::value(Option::<String>::None))
        .col_expr(Column::TimedOutPasses, Expr::value(0))
        .col_expr(
            Column::PendingSince,
            Expr::case(
                caught_up.clone(),
                Expr::value(Option::<chrono::DateTime<Utc>>::None),
            )
            .finally(Expr::col(Column::PendingSince))
            .into(),
        )
        .col_expr(
            Column::NextSyncAt,
            Expr::case(
                caught_up.or(Expr::col(Column::SyncOnCommit).eq(false)),
                Expr::value(next_sync_at.map(FarDate::from)),
            )
            .finally(Expr::value(due_now()))
            .into(),
        )
        .col_expr(Column::LeaseToken, Expr::value(Option::<String>::None))
        .col_expr(
            Column::LeaseAcquiredAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(Column::Id.eq(id))
        .filter(Column::LeaseToken.eq(token))
        .exec(db)
        .await
        .context("db: record a push mirror pass")?;
    Ok(recorded.rows_affected > 0)
}

/// A pass failed. The mirror stays behind and is retried at `retry_at`.
/// `timed_out_passes` is how many in a row ran into a time limit by now.
pub async fn record_failure(
    db: &DatabaseConnection,
    id: i64,
    token: &str,
    error: &str,
    timed_out_passes: i32,
    retry_at: chrono::DateTime<Utc>,
) -> Result<bool> {
    let recorded = Entity::update_many()
        .col_expr(Column::LastSyncAt, Expr::value(Utc::now()))
        .col_expr(
            Column::LastSyncError,
            Expr::value(bounded_sync_error(error)),
        )
        .col_expr(Column::TimedOutPasses, Expr::value(timed_out_passes))
        .col_expr(Column::NextSyncAt, Expr::value(FarDate::from(retry_at)))
        .col_expr(Column::LeaseToken, Expr::value(Option::<String>::None))
        .col_expr(
            Column::LeaseAcquiredAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(Column::Id.eq(id))
        .filter(Column::LeaseToken.eq(token))
        .exec(db)
        .await
        .context("db: record a failed push mirror pass")?;
    Ok(recorded.rows_affected > 0)
}

/// What the metrics need: how many enabled mirrors failed their last pass, and
/// the oldest ref move an enabled mirror has not received yet.
pub async fn health(db: &DatabaseConnection) -> Result<(u64, Option<chrono::DateTime<Utc>>)> {
    let failing = Entity::find()
        .filter(Column::Enabled.eq(true))
        .filter(Column::LastSyncError.is_not_null())
        .count(db)
        .await
        .context("db: count failing push mirrors")?;
    let oldest = Entity::find()
        .filter(Column::Enabled.eq(true))
        .filter(Column::PendingSince.is_not_null())
        .order_by_asc(Column::PendingSince)
        .one(db)
        .await
        .context("db: oldest pending push mirror")?
        .and_then(|mirror| mirror.pending_since);
    Ok((failing, oldest))
}

use crate::entities::{ci_cache_entry, ci_retention_policy};
use crate::far_date::FarDate;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::*;

pub const DEFAULT_ARTIFACT_RETENTION_DAYS: i32 = 30;
pub const DEFAULT_CACHE_RETENTION_DAYS: i32 = 7;
/// The longest any of them can be set to.
pub const MAX_RETENTION_DAYS: i32 = 3650;

pub async fn get_policy(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<ci_retention_policy::Model> {
    Ok(ci_retention_policy::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("db: get CI retention policy")?
        .unwrap_or(ci_retention_policy::Model {
            repo_id,
            artifact_retention_days: DEFAULT_ARTIFACT_RETENTION_DAYS,
            cache_retention_days: DEFAULT_CACHE_RETENTION_DAYS,
            log_retention_days: None,
            updated_at: Utc::now(),
        }))
}

/// Store a repository's retention policy, creating the row on first use.
///
/// `repo_id` is the table's primary key, and the lookup below is a separate
/// statement from the insert that follows it. Two admins saving the settings
/// form at once both read `None` and both insert; one meets the key. That loss
/// says the policy row this call wanted now exists, so it is resolved by
/// re-reading it and writing this call's days onto it — last save wins, all
/// numbers from the same submission, never one field from each.
///
/// `log_days` is `None` from a client that says nothing of logs, and what the
/// policy has stays; `Some(None)` takes the repository's own limit off.
///
/// Only a UNIQUE/primary-key violation is treated this way. A foreign key
/// failure (no such repository) or a broken connection stays an error: the
/// policy genuinely was not stored, and answering `200` would tell an admin
/// their retention window changed when it did not.
///
/// `None` means an existing policy disappeared under a repository cascade
/// before this call's update. That DELETE is authoritative and this primitive
/// never recreates the policy from its stale snapshot.
pub async fn upsert_policy(
    db: &DatabaseConnection,
    repo_id: i64,
    artifact_days: i32,
    cache_days: i32,
    log_days: Option<Option<i32>>,
) -> Result<Option<ci_retention_policy::Model>> {
    if let Some(model) = ci_retention_policy::Entity::find_by_id(repo_id)
        .one(db)
        .await?
    {
        return apply_policy(db, model, artifact_days, cache_days, log_days).await;
    }

    let insert = ci_retention_policy::ActiveModel {
        repo_id: Set(repo_id),
        artifact_retention_days: Set(artifact_days),
        cache_retention_days: Set(cache_days),
        log_retention_days: Set(log_days.flatten()),
        updated_at: Set(Utc::now()),
    }
    .insert(db)
    .await;

    match insert {
        Ok(created) => Ok(Some(created)),
        Err(error) if crate::is_unique_violation(&error) => {
            match ci_retention_policy::Entity::find_by_id(repo_id)
                .one(db)
                .await?
            {
                Some(model) => apply_policy(db, model, artifact_days, cache_days, log_days).await,
                // Not there after all, so the collision was on some other
                // constraint. Report the original failure.
                None => Err(error).context("db: create CI retention policy"),
            }
        }
        Err(error) => Err(error).context("db: create CI retention policy"),
    }
}

/// Write this call's retention days onto an existing policy row.
///
/// The observed model supplies only the stable primary key. A repository
/// cascade between the read and this write returns `None`, never SeaORM's
/// backend-shaped `RecordNotUpdated` and never a resurrected policy.
pub async fn apply_policy(
    db: &DatabaseConnection,
    model: ci_retention_policy::Model,
    artifact_days: i32,
    cache_days: i32,
    log_days: Option<Option<i32>>,
) -> Result<Option<ci_retention_policy::Model>> {
    let repo_id = model.repo_id;
    let mut update = ci_retention_policy::Entity::update_many();
    if let Some(log_days) = log_days {
        update = update.col_expr(
            ci_retention_policy::Column::LogRetentionDays,
            Expr::value(log_days),
        );
    }
    let updated = update
        .col_expr(
            ci_retention_policy::Column::ArtifactRetentionDays,
            Expr::value(artifact_days),
        )
        .col_expr(
            ci_retention_policy::Column::CacheRetentionDays,
            Expr::value(cache_days),
        )
        .col_expr(
            ci_retention_policy::Column::UpdatedAt,
            Expr::value(Utc::now()),
        )
        .filter(ci_retention_policy::Column::RepoId.eq(repo_id))
        .exec(db)
        .await
        .context("db: update CI retention policy")?;
    match updated.rows_affected {
        0 | 1 => {}
        rows => {
            anyhow::bail!("db: CI retention policy update affected {rows} rows for repo {repo_id}")
        }
    }

    // MySQL reports zero changed rows for a no-op update. Re-read the stable
    // primary key on every backend so zero means absence only when the
    // repository cascade actually removed the policy.
    ci_retention_policy::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("db: find updated CI retention policy")
}

pub fn expires_after(days: i32) -> chrono::DateTime<Utc> {
    Utc::now() + Duration::days(days as i64)
}

/// Register the archive at `file_path` under `key_hash`, in the place of the one
/// at `replaces`, and answer with the row as it is then.
///
/// The row is changed only while it still names `replaces`, or while there is
/// none. So of several publications that read the same row one takes its place,
/// and the caller knows for certain which archive it has replaced. The others
/// are answered with the row of the one that did, and their own archive is in no
/// use: had they been a moment earlier, it would have been replaced by now
/// (card_b54639cac659).
///
/// A row that is gone altogether, as retention or a caller with nothing to
/// replace leaves it, is written anew. `(repo_id, key_hash)` is UNIQUE
/// (`uq_ci_cache_entries_repo_key`), which decides between two that do so.
///
/// Each statement has a transaction of its own. On MySQL an `UPDATE` that finds
/// no row keeps others from inserting it, and two publications that both held
/// that lock while inserting would wait for each other.
///
/// `sha256` is `None` only for a caller that has no digest; the row then keeps
/// the one it had. A foreign key failure (no such repository) or a broken
/// connection is an error: nothing was registered, and the caller must roll back
/// its archive.
#[allow(clippy::too_many_arguments)]
pub async fn replace_cache_entry(
    db: &DatabaseConnection,
    repo_id: i64,
    key_hash: &str,
    replaces: Option<&str>,
    file_path: &str,
    size: i64,
    sha256: Option<&str>,
    retention_days: i32,
) -> Result<ci_cache_entry::Model> {
    let now = Utc::now();
    let expires_at = FarDate::from(now + Duration::days(retention_days as i64));
    // Another turn takes a row that came and went between two statements.
    for _ in 0..3 {
        let mut registered = false;
        if let Some(replaces) = replaces {
            registered =
                crate::contention::retry_transaction("replace a CI cache entry", || async {
                    let transaction = db.begin().await.context("db: begin CI cache entry")?;
                    let mut change = ci_cache_entry::Entity::update_many()
                        .col_expr(ci_cache_entry::Column::FilePath, Expr::value(file_path))
                        .col_expr(ci_cache_entry::Column::Size, Expr::value(size))
                        .col_expr(ci_cache_entry::Column::ExpiresAt, Expr::value(expires_at));
                    if let Some(sha256) = sha256 {
                        change =
                            change.col_expr(ci_cache_entry::Column::Sha256, Expr::value(sha256));
                    }
                    let changed = change
                        .filter(ci_cache_entry::Column::RepoId.eq(repo_id))
                        .filter(ci_cache_entry::Column::KeyHash.eq(key_hash))
                        .filter(ci_cache_entry::Column::FilePath.eq(replaces))
                        .exec(&transaction)
                        .await
                        .context("db: replace CI cache entry")?;
                    crate::commit_transaction(transaction, "db: commit CI cache entry").await?;
                    Ok(changed.rows_affected > 0)
                })
                .await?;
        }
        if !registered {
            registered = crate::contention::retry_transaction("add a CI cache entry", || async {
                let transaction = db.begin().await.context("db: begin CI cache entry")?;
                let added = ci_cache_entry::Entity::insert(ci_cache_entry::ActiveModel {
                    repo_id: Set(repo_id),
                    key_hash: Set(key_hash.to_string()),
                    file_path: Set(file_path.to_string()),
                    size: Set(size),
                    sha256: Set(sha256.map(str::to_string)),
                    created_at: Set(now),
                    expires_at: Set(expires_at),
                    ..Default::default()
                })
                .exec_without_returning(&transaction)
                .await;
                match added {
                    Ok(_) => {
                        crate::commit_transaction(transaction, "db: commit CI cache entry").await?;
                        Ok(true)
                    }
                    Err(error) if crate::is_unique_violation(&error) => {
                        transaction
                            .rollback()
                            .await
                            .context("db: roll back a CI cache entry that is there already")?;
                        Ok(false)
                    }
                    Err(error) => Err(error).context("db: add CI cache entry"),
                }
            })
            .await?;
        }

        let entry = find_cache_entry(db, repo_id, key_hash).await;
        if registered {
            // It is there by now, whether or not it can be read back.
            return entry
                .context(crate::CommitOutcomeUnknown)?
                .with_context(|| {
                    format!("db: the CI cache entry of repo {repo_id} is gone again")
                });
        }
        if let Some(entry) = entry? {
            return Ok(entry);
        }
    }

    anyhow::bail!("db: the CI cache entry of repo {repo_id}, key {key_hash} keeps coming and going")
}

/// Extend the lifetime of the exact publication a reader observed.
///
/// A download or restore must not call [`replace_cache_entry`]: if a new upload
/// lands after the read, writing the whole publication would point the row back at
/// the old archive and could resurrect bytes the successful upload is retiring.
/// `false` means that exact publication was replaced or deleted meanwhile.
pub async fn refresh_cache_entry(
    db: &DatabaseConnection,
    observed: &ci_cache_entry::Model,
    retention_days: i32,
) -> Result<bool> {
    let result = ci_cache_entry::Entity::update_many()
        .col_expr(
            ci_cache_entry::Column::ExpiresAt,
            Expr::value(FarDate::from(expires_after(retention_days))),
        )
        .filter(ci_cache_entry::Column::Id.eq(observed.id))
        .filter(ci_cache_entry::Column::RepoId.eq(observed.repo_id))
        .filter(ci_cache_entry::Column::KeyHash.eq(observed.key_hash.clone()))
        .filter(ci_cache_entry::Column::FilePath.eq(observed.file_path.clone()))
        .exec(db)
        .await
        .context("db: refresh CI cache entry")?;
    if result.rows_affected > 1 {
        anyhow::bail!(
            "db: CI cache refresh affected {} rows for id {}",
            result.rows_affected,
            observed.id
        );
    }

    // MySQL can report zero for a no-op UPDATE. Re-read the same publication on
    // every backend instead of treating the row count as absence.
    Ok(find_cache_entry(db, observed.repo_id, &observed.key_hash)
        .await?
        .is_some_and(|current| {
            current.id == observed.id && current.file_path == observed.file_path
        }))
}

pub async fn list_expired_cache(db: &DatabaseConnection) -> Result<Vec<ci_cache_entry::Model>> {
    ci_cache_entry::Entity::find()
        .filter(
            ci_cache_entry::Column::ExpiresAt
                .lte(FarDate::bound(db.get_database_backend(), Utc::now())),
        )
        .all(db)
        .await
        .context("db: list expired CI caches")
}
/// How many cache entries `repo_id` holds, and how many bytes they declare.
///
/// Expired rows count: an expired entry still names an archive on disk until
/// the sweep retires it, and the budget counts what occupies the volume.
pub async fn repo_cache_usage(db: &DatabaseConnection, repo_id: i64) -> Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        ci_cache_entry::Entity::find().filter(ci_cache_entry::Column::RepoId.eq(repo_id)),
        ci_cache_entry::Column::Id,
        ci_cache_entry::Column::Size,
        "db: sum the CI cache entries of a repository",
    )
    .await
}

pub async fn find_cache_entry(
    db: &DatabaseConnection,
    repo_id: i64,
    key_hash: &str,
) -> Result<Option<ci_cache_entry::Model>> {
    ci_cache_entry::Entity::find()
        .filter(ci_cache_entry::Column::RepoId.eq(repo_id))
        .filter(ci_cache_entry::Column::KeyHash.eq(key_hash))
        .one(db)
        .await
        .context("db: find CI cache entry")
}

/// Check whether one repository's metadata still owns an exact cache archive.
///
/// Publication recovery is the only caller. The archive name is
/// request-private, but it is still scoped by `repo_id` here so this primitive
/// cannot accidentally turn a path copied from one repository into ownership
/// proof supplied by another.
///
/// The name decides, not the path to it: a row keeps the directory as its
/// writer spelled it, and that can differ from how the caller spells it.
pub async fn exists_by_file_path(
    db: &DatabaseConnection,
    repo_id: i64,
    file_path: &str,
) -> Result<bool> {
    let name = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    let named = Condition::all()
        .add(ci_cache_entry::Column::RepoId.eq(repo_id))
        .add(
            Condition::any()
                .add(ci_cache_entry::Column::FilePath.eq(file_path))
                .add(ci_cache_entry::Column::FilePath.ends_with(format!("/{name}"))),
        );
    Ok(crate::find_decided::<ci_cache_entry::Entity>(db, named)
        .await
        .context("db: find CI cache entry by file path")?
        .is_some())
}
/// Delete only the expired publication the caller actually observed.
///
/// Retention lists rows before it stages their archives. A download, restore or
/// upload can refresh or replace that row in between; filtering on the stable
/// identity, publication path and *current* expiry keeps the stale sweep from
/// deleting the now-live entry. `false` is normal convergence, not a failure.
pub async fn delete_cache_entry_if_expired(
    db: &DatabaseConnection,
    observed: &ci_cache_entry::Model,
) -> Result<bool> {
    let transaction = db
        .begin()
        .await
        .context("db: begin delete CI cache entry")?;
    let result = ci_cache_entry::Entity::delete_many()
        .filter(ci_cache_entry::Column::Id.eq(observed.id))
        .filter(ci_cache_entry::Column::RepoId.eq(observed.repo_id))
        .filter(ci_cache_entry::Column::KeyHash.eq(observed.key_hash.clone()))
        .filter(ci_cache_entry::Column::FilePath.eq(observed.file_path.clone()))
        .filter(
            ci_cache_entry::Column::ExpiresAt
                .lte(FarDate::bound(db.get_database_backend(), Utc::now())),
        )
        .exec(&transaction)
        .await
        .context("db: delete CI cache entry")?;
    anyhow::ensure!(
        result.rows_affected <= 1,
        "db: expired CI cache delete affected {} rows for id {}",
        result.rows_affected,
        observed.id
    );
    crate::commit_transaction(transaction, "db: commit delete CI cache entry").await?;
    Ok(result.rows_affected == 1)
}

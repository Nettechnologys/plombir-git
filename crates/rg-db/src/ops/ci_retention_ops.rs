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
        .unwrap_or_else(|| default_policy(repo_id)))
}

/// What holds for a repository that has chosen nothing.
fn default_policy(repo_id: i64) -> ci_retention_policy::Model {
    ci_retention_policy::Model {
        repo_id,
        artifact_retention_days: DEFAULT_ARTIFACT_RETENTION_DAYS,
        cache_retention_days: DEFAULT_CACHE_RETENTION_DAYS,
        log_retention_days: None,
        updated_at: Utc::now(),
    }
}

/// What a repository's retention policy was before it was saved, and what it is.
#[derive(Debug)]
pub struct SavedPolicy {
    pub was: ci_retention_policy::Model,
    pub is: ci_retention_policy::Model,
}

/// Save how long `repo_id` keeps its artifacts, caches and logs, for `by`, an
/// administrator of it. Whoever saves last wins, with all numbers of one submission:
/// the writers take turns at the repository's row.
///
/// `log_days` is `None` from a client that says nothing of logs, and what the
/// policy has stays; `Some(None)` takes the repository's own limit off.
pub async fn upsert_policy(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    artifact_days: i32,
    cache_days: i32,
    log_days: Option<Option<i32>>,
) -> Result<Option<SavedPolicy>> {
    crate::contention::retry_transaction("save a CI retention policy", || async {
        let transaction = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
        super::administration_ops::lock_repository(&transaction, repo_id).await?;
        let policy = ci_retention_policy::Entity::find_by_id(repo_id)
            .one(&transaction)
            .await?;
        let was = policy.clone().unwrap_or_else(|| default_policy(repo_id));
        let is = match policy {
            Some(policy) => {
                apply_policy(&transaction, policy, artifact_days, cache_days, log_days).await?
            }
            None => Some(
                ci_retention_policy::ActiveModel {
                    repo_id: Set(repo_id),
                    artifact_retention_days: Set(artifact_days),
                    cache_retention_days: Set(cache_days),
                    log_retention_days: Set(log_days.flatten()),
                    updated_at: Set(Utc::now()),
                }
                .insert(&transaction)
                .await
                .context("db: create CI retention policy")?,
            ),
        };
        transaction.commit().await?;
        Ok(is.map(|is| SavedPolicy { was, is }))
    })
    .await
}

/// Write this call's retention days onto an existing policy row.
///
/// The observed model supplies only the stable primary key. A repository
/// cascade between the read and this write returns `None`, never SeaORM's
/// backend-shaped `RecordNotUpdated` and never a resurrected policy.
pub async fn apply_policy(
    db: &impl ConnectionTrait,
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
/// Structured scope, path-set version, and literal key stored on protocol-12
/// `ci_cache_entries` rows to support indexed `restore-keys` prefix lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheKeyMeta<'a> {
    pub scope_hash: &'a str,
    pub version_hash: &'a str,
    pub cache_key: &'a str,
}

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
    replace_cache_entry_with_meta(
        db,
        repo_id,
        key_hash,
        replaces,
        file_path,
        size,
        sha256,
        retention_days,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn replace_cache_entry_with_meta(
    db: &DatabaseConnection,
    repo_id: i64,
    key_hash: &str,
    replaces: Option<&str>,
    file_path: &str,
    size: i64,
    sha256: Option<&str>,
    retention_days: i32,
    meta: Option<CacheKeyMeta<'_>>,
) -> Result<ci_cache_entry::Model> {
    replace_cache_entry_for_job(
        db,
        repo_id,
        key_hash,
        replaces,
        file_path,
        size,
        sha256,
        retention_days,
        meta,
        None,
    )
    .await
}

#[derive(Debug)]
pub struct StaleCacheAttempt;
impl std::fmt::Display for StaleCacheAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the job attempt is no longer running")
    }
}
impl std::error::Error for StaleCacheAttempt {}

async fn begin_cache_publication(
    db: &DatabaseConnection,
    job: Option<(i64, i64)>,
) -> Result<sea_orm::DatabaseTransaction> {
    let transaction = db.begin().await.context("db: begin CI cache entry")?;
    if let Some((id, attempt)) = job {
        if !super::artifact_ops::lock_running_attempt(&transaction, id, attempt).await? {
            transaction
                .rollback()
                .await
                .context("db: roll back stale cache publication")?;
            return Err(StaleCacheAttempt.into());
        }
    }
    Ok(transaction)
}

/// A live key short-circuits publication but must still reject a canceled attempt.
pub async fn check_cache_attempt(db: &DatabaseConnection, job: (i64, i64)) -> Result<()> {
    begin_cache_publication(db, Some(job))
        .await?
        .commit()
        .await
        .context("db: check running cache attempt")
}

#[allow(clippy::too_many_arguments)]
pub async fn replace_cache_entry_for_job(
    db: &DatabaseConnection,
    repo_id: i64,
    key_hash: &str,
    replaces: Option<&str>,
    file_path: &str,
    size: i64,
    sha256: Option<&str>,
    retention_days: i32,
    meta: Option<CacheKeyMeta<'_>>,
    job: Option<(i64, i64)>,
) -> Result<ci_cache_entry::Model> {
    let now = Utc::now();
    let expires_at = FarDate::from(now + Duration::days(retention_days as i64));
    // Another turn takes a row that came and went between two statements.
    for _ in 0..3 {
        let mut registered = false;
        if let Some(replaces) = replaces {
            registered =
                crate::contention::retry_transaction("replace a CI cache entry", || async {
                    let transaction = begin_cache_publication(db, job).await?;
                    let mut change = ci_cache_entry::Entity::update_many()
                        .col_expr(ci_cache_entry::Column::FilePath, Expr::value(file_path))
                        .col_expr(ci_cache_entry::Column::Size, Expr::value(size))
                        .col_expr(ci_cache_entry::Column::CreatedAt, Expr::value(now))
                        .col_expr(ci_cache_entry::Column::ExpiresAt, Expr::value(expires_at));
                    if let Some(sha256) = sha256 {
                        change =
                            change.col_expr(ci_cache_entry::Column::Sha256, Expr::value(sha256));
                    }
                    if let Some(meta) = meta {
                        change = change
                            .col_expr(
                                ci_cache_entry::Column::ScopeHash,
                                Expr::value(meta.scope_hash),
                            )
                            .col_expr(
                                ci_cache_entry::Column::VersionHash,
                                Expr::value(meta.version_hash),
                            )
                            .col_expr(
                                ci_cache_entry::Column::CacheKey,
                                Expr::value(meta.cache_key),
                            );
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
                let transaction = begin_cache_publication(db, job).await?;
                let added = ci_cache_entry::Entity::insert(ci_cache_entry::ActiveModel {
                    repo_id: Set(repo_id),
                    key_hash: Set(key_hash.to_string()),
                    file_path: Set(file_path.to_string()),
                    size: Set(size),
                    sha256: Set(sha256.map(str::to_string)),
                    scope_hash: Set(meta.map(|m| m.scope_hash.to_string())),
                    version_hash: Set(meta.map(|m| m.version_hash.to_string())),
                    cache_key: Set(meta.map(|m| m.cache_key.to_string())),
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
                        crate::roll_back_failed(transaction, "a CI cache entry").await;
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
/// A deleted ref must stop serving its entries immediately. The ordinary
/// retention sweep owns removal of both metadata and files, including recovery.
pub async fn expire_cache_scope(
    db: &DatabaseConnection,
    repo_id: i64,
    scope_hash: &str,
) -> Result<()> {
    ci_cache_entry::Entity::update_many()
        .col_expr(
            ci_cache_entry::Column::ExpiresAt,
            Expr::value(FarDate::from(Utc::now() - Duration::seconds(1))),
        )
        .filter(ci_cache_entry::Column::RepoId.eq(repo_id))
        .filter(ci_cache_entry::Column::ScopeHash.eq(scope_hash))
        .exec(db)
        .await
        .context("db: expire caches of a deleted ref")?;
    Ok(())
}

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
        .filter(
            ci_cache_entry::Column::ExpiresAt
                .gt(FarDate::bound(db.get_database_backend(), Utc::now())),
        )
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
            current.id == observed.id
                && current.file_path == observed.file_path
                && current.expires_at > Utc::now()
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

/// Smallest valid UTF-8 string strictly greater than every valid UTF-8 string
/// starting with `prefix`, or `None` when `prefix` is empty or consists solely
/// of `char::MAX` (`U+10FFFF`).
///
/// Because UTF-8 preserves Unicode scalar-value ordering, `s >= prefix &&
/// s < upper` under byte-order comparison (`BINARY` on SQLite, `COLLATE "C"`
/// on PostgreSQL, `VARBINARY` on MySQL/MariaDB) matches every and only valid
/// UTF-8 string with prefix `prefix`.
pub fn next_utf8_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while matches!(chars.last(), Some(&char::MAX)) {
        chars.pop();
    }
    let last = chars.pop()?;
    let next = if last == '\u{D7FF}' {
        '\u{E000}'
    } else {
        char::from_u32(last as u32 + 1)?
    };
    chars.push(next);
    Some(chars.into_iter().collect())
}

/// Smallest byte sequence strictly greater than every byte sequence starting
/// with `prefix`, or `None` when `prefix` is empty or consists solely of `0xFF`.
pub fn next_bytes_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = prefix.to_vec();
    while bytes.last() == Some(&0xFF) {
        bytes.pop();
    }
    let last = bytes.last_mut()?;
    *last += 1;
    Some(bytes)
}

/// Find the newest live, non-empty cache entry in `(repo_id, scope_hash,
/// version_hash)` whose `cache_key` starts with `prefix`.
///
/// Uses the B-tree index `idx_ci_cache_entries_prefix_lookup` in byte order on
/// all three database engines (`BINARY` on SQLite, `COLLATE "C"` on PostgreSQL,
/// virtual `cache_key_exact VARBINARY(2048)` on MySQL/MariaDB).
#[allow(clippy::too_many_arguments)]
pub async fn find_latest_cache_by_prefix(
    db: &DatabaseConnection,
    repo_id: i64,
    scope_hash: &str,
    version_hash: &str,
    prefix: &str,
    now: chrono::DateTime<Utc>,
    empty_archive_bytes: i64,
) -> Result<Option<ci_cache_entry::Model>> {
    if prefix.is_empty() {
        return Ok(None);
    }
    let query = cache_prefix_query(
        db.get_database_backend(),
        repo_id,
        scope_hash,
        version_hash,
        prefix,
        now,
        empty_archive_bytes,
    );
    let found = query
        .one(db)
        .await
        .context("db: find latest CI cache entry by prefix")?;

    Ok(found.filter(|entry| {
        entry
            .cache_key
            .as_deref()
            .is_some_and(|key| key.starts_with(prefix))
    }))
}

/// Shared with the parameterized EXPLAIN test, including the live-entry
/// predicates and ordering used to select the newest matching key.
pub fn cache_prefix_query(
    backend: DatabaseBackend,
    repo_id: i64,
    scope_hash: &str,
    version_hash: &str,
    prefix: &str,
    now: chrono::DateTime<Utc>,
    empty_archive_bytes: i64,
) -> Select<ci_cache_entry::Entity> {
    let bound = FarDate::bound(backend, now);

    let mut query = ci_cache_entry::Entity::find()
        .filter(ci_cache_entry::Column::RepoId.eq(repo_id))
        .filter(ci_cache_entry::Column::ScopeHash.eq(scope_hash))
        .filter(ci_cache_entry::Column::VersionHash.eq(version_hash))
        .filter(ci_cache_entry::Column::ExpiresAt.gt(bound))
        .filter(ci_cache_entry::Column::Size.ne(empty_archive_bytes));

    if backend == DatabaseBackend::MySql {
        let col = sea_orm::sea_query::Alias::new("cache_key_exact");
        let prefix_bytes = prefix.as_bytes();
        query = query.filter(Expr::col(col.clone()).gte(prefix_bytes.to_vec()));
        if let Some(upper) = next_bytes_prefix(prefix_bytes) {
            query = query.filter(Expr::col(col).lt(upper));
        }
    } else {
        query = query.filter(ci_cache_entry::Column::CacheKey.gte(prefix));
        if let Some(upper) = next_utf8_prefix(prefix) {
            query = query.filter(ci_cache_entry::Column::CacheKey.lt(upper));
        }
    }

    query
        .order_by_desc(ci_cache_entry::Column::CreatedAt)
        .order_by_desc(ci_cache_entry::Column::Id)
        .limit(1)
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

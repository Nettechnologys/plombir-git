//! Database operations for releases and release assets.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::release::{
    self, ActiveModel as ReleaseActiveModel, Entity as ReleaseEntity, Model as ReleaseModel,
};
use crate::entities::release_asset::{
    self, ActiveModel as AssetActiveModel, Entity as AssetEntity, Model as AssetModel,
};
use crate::exact;

/// Find a release by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<ReleaseModel>> {
    ReleaseEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find release by id")
}

/// Find a release by repo_id and tag_name.
pub async fn find_by_repo_and_tag(
    db: &DatabaseConnection,
    repo_id: i64,
    tag_name: &str,
) -> Result<Option<ReleaseModel>> {
    by_tag_query(db.get_database_backend(), repo_id, tag_name)
        .one(db)
        .await
        .context("db: find release by repo and tag")
}

pub(crate) fn by_tag_query(
    backend: DbBackend,
    repo_id: i64,
    tag_name: &str,
) -> Select<ReleaseEntity> {
    ReleaseEntity::find()
        .filter(release::Column::RepoId.eq(repo_id))
        .filter(exact::eq(backend, release::Column::TagName, tag_name))
}

/// The tag every release of a repository is published under — what an import
/// receipt compares with the releases its source listed.
pub async fn tag_names_in_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<String>> {
    ReleaseEntity::find()
        .select_only()
        .column(release::Column::TagName)
        .filter(release::Column::RepoId.eq(repo_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: list release tags of a repository")
}

/// List releases for a repo with pagination.
pub async fn list_by_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    include_drafts: bool,
    offset: u64,
    limit: u64,
) -> Result<(Vec<ReleaseModel>, i64)> {
    let base = page_query(repo_id, include_drafts);

    let total = base.clone().count(db).await.context("db: count releases")? as i64;

    let releases = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list releases")?;

    Ok((releases, total))
}

/// The ordered selection [`list_by_repo`] cuts a page from, kept apart so
/// `query_plan_tests` explains the statement the server sends.
pub(crate) fn page_query(repo_id: i64, include_drafts: bool) -> Select<ReleaseEntity> {
    let query = ReleaseEntity::find().filter(release::Column::RepoId.eq(repo_id));
    let query = if include_drafts {
        query
    } else {
        query.filter(release::Column::IsDraft.eq(false))
    };
    query
        .order_by_desc(release::Column::CreatedAt)
        .order_by_desc(release::Column::Id)
}

/// Create a new release. An error that is not [`crate::CommitOutcomeUnknown`]
/// leaves no row.
pub async fn create(db: &DatabaseConnection, model: ReleaseActiveModel) -> Result<ReleaseModel> {
    crate::contention::retry_transaction("create a release", || create_once(db, model.clone()))
        .await
}

async fn create_once(db: &DatabaseConnection, model: ReleaseActiveModel) -> Result<ReleaseModel> {
    let transaction = db.begin().await.context("db: begin create release")?;
    let created = model
        .insert(&transaction)
        .await
        .context("db: create release")?;
    crate::commit_transaction(transaction, "db: commit create release").await?;
    Ok(created)
}

/// Persisted release row together with the exact field transitions performed
/// by the single locked update transaction.
#[derive(Debug)]
pub struct ReleaseUpdateRecord {
    pub release: Box<ReleaseModel>,
    /// `true` iff this transaction atomically moved `is_draft` from `true` to `false`.
    pub published: bool,
    /// `Some(next)` iff this transaction changed `is_draft` to `next`.
    pub draft_changed: Option<bool>,
    /// `Some(next)` iff this transaction changed `is_prerelease` to `next`.
    pub prerelease_changed: Option<bool>,
}

/// Outcome of [`update_guarded`] / [`update_guarded_checked`].
#[derive(Debug)]
pub enum ReleaseUpdateOutcome {
    /// The release was updated with its exact committed field transitions.
    Updated(ReleaseUpdateRecord),
    /// The release no longer exists.
    NotFound,
    /// `allow_publish` was `false` (the caller's pre-read snapshot saw an
    /// already-published release and skipped tag checks), but the locked row in
    /// the database is currently a draft and `is_draft = Some(false)` was
    /// requested. The transaction was rolled back without modifying the row so
    /// the caller can re-read and run tag checks before publishing.
    NeedsPublishCheck,
}

/// Update a release.
///
/// The caller's lookup is a separate statement, so a concurrent delete can
/// win before this write. `None` keeps that ordinary absence out of SeaORM's
/// backend-shaped `RecordNotUpdated` error.
///
/// With the release comes whether this very call made a draft public. Of several
/// that try at once one did, which a lookup beforehand cannot say.
#[allow(clippy::too_many_arguments)]
pub async fn update(
    db: &DatabaseConnection,
    id: i64,
    title: Option<String>,
    body: Option<String>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(ReleaseModel, bool)>> {
    match update_guarded(
        db,
        id,
        title,
        body,
        is_draft,
        is_prerelease,
        updated_at,
        true,
    )
    .await?
    {
        ReleaseUpdateOutcome::Updated(record) => Ok(Some((*record.release, record.published))),
        ReleaseUpdateOutcome::NotFound => Ok(None),
        ReleaseUpdateOutcome::NeedsPublishCheck => {
            unreachable!("update_guarded with allow_publish=true never returns NeedsPublishCheck")
        }
    }
}

/// [`update_guarded_checked`] without an extra in-transaction publish policy
/// callback (for callers that only test or rely on `allow_publish`).
#[allow(clippy::too_many_arguments)]
pub async fn update_guarded(
    db: &DatabaseConnection,
    id: i64,
    title: Option<String>,
    body: Option<String>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    updated_at: chrono::DateTime<chrono::Utc>,
    allow_publish: bool,
) -> Result<ReleaseUpdateOutcome> {
    update_guarded_checked(
        db,
        id,
        title,
        body,
        is_draft,
        is_prerelease,
        updated_at,
        allow_publish,
        |_, _| Box::pin(std::future::ready(Ok(()))),
    )
    .await
}

/// Update a release inside a single locked transaction.
///
/// Always acquires the row lock before reading `current`, decides in one place
/// whether this call transitions `is_draft` from `true` to `false`
/// (`publishing`), and executes at most one `UPDATE`:
/// - when `publishing && !allow_publish`, rolls back and returns
///   [`ReleaseUpdateOutcome::NeedsPublishCheck`] without writing;
/// - when `publishing && allow_publish`, runs `check_publish(&transaction, &current)`
///   inside the same transaction (DB-only policy re-check) before writing;
/// - returns the exact committed `draft_changed` and `prerelease_changed`
///   transitions performed by this call.
#[allow(clippy::too_many_arguments)]
pub async fn update_guarded_checked<F>(
    db: &DatabaseConnection,
    id: i64,
    title: Option<String>,
    body: Option<String>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    updated_at: chrono::DateTime<chrono::Utc>,
    allow_publish: bool,
    check_publish: F,
) -> Result<ReleaseUpdateOutcome>
where
    F: for<'a> FnOnce(
        &'a DatabaseTransaction,
        &'a ReleaseModel,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>,
    >,
{
    let transaction = db.begin().await.context("db: begin update release")?;
    // Acquire the row lock before reading so no concurrent publish/unpublish
    // can slip between inspecting `is_draft` and writing the update (SQLite
    // via write pool, PostgreSQL, MySQL, MariaDB). On MySQL/MariaDB REPEATABLE
    // READ, the first SELECT happens after the locking UPDATE and observes the
    // latest committed row and policy state.
    lock(&transaction, id).await?;
    let Some(current) = ReleaseEntity::find_by_id(id)
        .one(&transaction)
        .await
        .context("db: read locked release before update")?
    else {
        crate::commit_transaction(transaction, "db: commit guarded release miss").await?;
        return Ok(ReleaseUpdateOutcome::NotFound);
    };
    let publishing = current.is_draft && is_draft == Some(false);
    if publishing && !allow_publish {
        // Roll back by dropping `transaction` without committing.
        return Ok(ReleaseUpdateOutcome::NeedsPublishCheck);
    }
    if publishing {
        check_publish(&transaction, &current).await?;
    }

    let draft_changed = is_draft.filter(|&next| next != current.is_draft);
    let prerelease_changed = is_prerelease.filter(|&next| next != current.is_prerelease);

    let mut update =
        ReleaseEntity::update_many().col_expr(release::Column::UpdatedAt, Expr::value(updated_at));
    if let Some(title) = title {
        update = update.col_expr(release::Column::Title, Expr::value(title));
    }
    if let Some(body) = body {
        update = update.col_expr(release::Column::Body, Expr::value(Some(body)));
    }
    if let Some(is_draft) = is_draft {
        update = update.col_expr(release::Column::IsDraft, Expr::value(is_draft));
    }
    if let Some(is_prerelease) = is_prerelease {
        update = update.col_expr(release::Column::IsPrerelease, Expr::value(is_prerelease));
    }

    let mut query = update.filter(release::Column::Id.eq(id));
    if is_draft.is_some() {
        // Defence in depth: enforce the exact pre-state observed under lock.
        query = query.filter(release::Column::IsDraft.eq(current.is_draft));
    }
    let result = query
        .exec(&transaction)
        .await
        .context("db: update release")?;
    // MySQL may report zero for a no-op update. The identity re-read
    // distinguishes that from a delete without depending on backend
    // affected-row settings.
    if result.rows_affected > 1 {
        anyhow::bail!(
            "db: release update affected {} rows for id {id}",
            result.rows_affected
        );
    }
    let updated = ReleaseEntity::find_by_id(id)
        .one(&transaction)
        .await
        .context("db: read the updated release")?;
    crate::commit_transaction(transaction, "db: commit update release").await?;
    Ok(match updated {
        Some(release) => ReleaseUpdateOutcome::Updated(ReleaseUpdateRecord {
            release: Box::new(release),
            published: publishing,
            draft_changed,
            prerelease_changed,
        }),
        None => ReleaseUpdateOutcome::NotFound,
    })
}

/// Make the draft `id` public as a part of `transaction`. `false` when there is
/// no such draft.
async fn make_public(
    transaction: &DatabaseTransaction,
    id: i64,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let result = ReleaseEntity::update_many()
        .col_expr(release::Column::IsDraft, Expr::value(false))
        .col_expr(release::Column::UpdatedAt, Expr::value(updated_at))
        .filter(release::Column::Id.eq(id))
        .filter(release::Column::IsDraft.eq(true))
        .exec(transaction)
        .await
        .context("db: publish release")?;
    Ok(result.rows_affected > 0)
}

/// Publish the draft `id`. `false` when there is no such draft any more: it was
/// published or deleted meanwhile.
pub async fn publish_draft(
    db: &DatabaseConnection,
    id: i64,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin publish release")?;
    let published = make_public(&transaction, id, updated_at).await?;
    crate::commit_transaction(transaction, "db: commit publish release").await?;
    Ok(published)
}

/// Delete the release `id` if it is still a draft.
pub async fn delete_draft(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let result = ReleaseEntity::delete_many()
        .filter(release::Column::Id.eq(id))
        .filter(release::Column::IsDraft.eq(true))
        .exec(db)
        .await
        .context("db: delete draft release")?;
    Ok(result.rows_affected > 0)
}

/// Keep the release `id`, and which assets it has, as they are until the
/// transaction ends. Call it before the transaction reads anything: it is an
/// `UPDATE` for the reasons given at [`super::package_ops::lock`]. A release that
/// is gone is left for the next statement to find.
pub async fn lock(transaction: &DatabaseTransaction, id: i64) -> Result<()> {
    ReleaseEntity::update_many()
        .col_expr(
            release::Column::UpdatedAt,
            Expr::col(release::Column::UpdatedAt),
        )
        .filter(release::Column::Id.eq(id))
        .exec(transaction)
        .await
        .context("db: lock release")?;
    Ok(())
}

/// Delete a release by ID, and its assets with it. `Ok(false)` means no such row.
///
/// The caller's lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_by_id(db: &impl ConnectionTrait, id: i64) -> Result<bool> {
    let result = ReleaseEntity::delete_by_id(id)
        .exec(db)
        .await
        .context("db: delete release")?;
    Ok(result.rows_affected > 0)
}

/// An id for the asset `model`, whose bytes have to be stored before its row is
/// there to be seen.
///
/// The row is written and deleted again. What is left of that is the number: no
/// backend gives it to another row, so a key built from it is this asset's alone.
pub async fn reserve_asset_id(db: &DatabaseConnection, model: AssetActiveModel) -> Result<i64> {
    let transaction = db.begin().await.context("db: begin reserve asset id")?;
    let reserved = model
        .insert(&transaction)
        .await
        .context("db: reserve asset id")?;
    AssetEntity::delete_by_id(reserved.id)
        .exec(&transaction)
        .await
        .context("db: take back the row of a reserved asset id")?;
    transaction
        .commit()
        .await
        .context("db: commit reserve asset id")?;
    Ok(reserved.id)
}

/// Create a release asset, under the id in `model` if it has one
/// ([`reserve_asset_id`]). An error that is not [`crate::CommitOutcomeUnknown`]
/// leaves no row.
pub async fn create_asset(db: &DatabaseConnection, model: AssetActiveModel) -> Result<AssetModel> {
    let transaction = db.begin().await.context("db: begin create asset")?;
    let id = match &model.id {
        ActiveValue::Set(id) => {
            let id = *id;
            AssetEntity::insert(model)
                .exec_without_returning(&transaction)
                .await
                .context("db: create asset")?;
            id
        }
        _ => {
            AssetEntity::insert(model)
                .exec(&transaction)
                .await
                .context("db: create asset")?
                .last_insert_id
        }
    };
    let created = AssetEntity::find_by_id(id)
        .one(&transaction)
        .await
        .context("db: read the created asset")?
        .context("db: the created asset cannot be read back")?;
    crate::commit_transaction(transaction, "db: commit create asset").await?;
    Ok(created)
}

/// List assets for a release.
pub async fn list_assets(db: &impl ConnectionTrait, release_id: i64) -> Result<Vec<AssetModel>> {
    AssetEntity::find()
        .filter(release_asset::Column::ReleaseId.eq(release_id))
        .order_by_asc(release_asset::Column::CreatedAt)
        .all(db)
        .await
        .context("db: list assets")
}

/// Find an asset by ID.
pub async fn find_asset_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<AssetModel>> {
    AssetEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find asset by id")
}

/// Delete an asset by ID. `Ok(false)` means no such row.
///
/// The caller's lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_asset_by_id(
    db: &DatabaseConnection,
    id: i64,
    audit: Option<&super::audit_log_ops::AuditEntry>,
) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin delete asset")?;
    let result = AssetEntity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete asset")?;
    if result.rows_affected > 0 {
        super::audit_log_ops::insert_with(&transaction, audit).await?;
    }
    crate::commit_transaction(transaction, "db: commit delete asset").await?;
    Ok(result.rows_affected > 0)
}

/// Store (or clear) the detached attestation envelope JSON for an asset.
///
/// The caller resolves the asset in a repository-scoped read before reaching
/// this write. A concurrent DELETE can therefore win in between; `None` keeps
/// that ordinary absence out of SeaORM's backend-shaped `RecordNotUpdated`.
pub async fn set_asset_attestation(
    db: &DatabaseConnection,
    id: i64,
    attestation: Option<String>,
) -> Result<Option<AssetModel>> {
    let result = AssetEntity::update_many()
        .col_expr(release_asset::Column::Attestation, Expr::value(attestation))
        .filter(release_asset::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: update asset attestation")?;
    match result.rows_affected {
        // MySQL may report zero for an unchanged envelope. Re-read the stable
        // identity so zero means absence only when the row is actually gone.
        0 | 1 => find_asset_by_id(db, id).await,
        rows => anyhow::bail!("db: asset attestation update affected {rows} rows for id {id}"),
    }
}

/// Increment an asset's download count atomically.
///
/// `Ok(false)` means a concurrent DELETE won before the write. Keeping the
/// addition inside the statement also prevents parallel downloads from
/// overwriting one another with the same stale count.
pub async fn increment_download_count(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let result = AssetEntity::update_many()
        .col_expr(
            release_asset::Column::DownloadCount,
            Expr::col(release_asset::Column::DownloadCount).add(1),
        )
        .filter(release_asset::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: increment asset download count")?;
    match result.rows_affected {
        0 => Ok(false),
        1 => Ok(true),
        rows => anyhow::bail!("db: asset download increment affected {rows} rows for id {id}"),
    }
}

/// How many assets `repo_id` has published, and how many bytes they declare.
///
/// `release_assets` carries only `release_id`, and the budget is per
/// repository, so the filter belongs on the joined release.
pub async fn repo_asset_usage(db: &DatabaseConnection, repo_id: i64) -> Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        AssetEntity::find()
            .join(JoinType::InnerJoin, release_asset::Relation::Release.def())
            .filter(release::Column::RepoId.eq(repo_id)),
        release_asset::Column::Id,
        release_asset::Column::Size,
        "db: sum the release assets of a repository",
    )
    .await
}

/// How many assets one release holds, for the per-release entry ceiling.
pub async fn count_assets(db: &DatabaseConnection, release_id: i64) -> Result<u64> {
    AssetEntity::find()
        .filter(release_asset::Column::ReleaseId.eq(release_id))
        .count(db)
        .await
        .context("db: count the assets of a release")
}

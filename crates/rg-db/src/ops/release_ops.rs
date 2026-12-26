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
    let transaction = db.begin().await.context("db: begin create release")?;
    let created = model
        .insert(&transaction)
        .await
        .context("db: create release")?;
    crate::commit_transaction(transaction, "db: commit create release").await?;
    Ok(created)
}

/// Update a release in one conditional statement.
///
/// The caller's lookup is a separate statement, so a concurrent delete can
/// win before this write. `None` keeps that ordinary absence out of SeaORM's
/// backend-shaped `RecordNotUpdated` error.
#[allow(clippy::too_many_arguments)]
pub async fn update(
    db: &DatabaseConnection,
    id: i64,
    title: Option<String>,
    body: Option<String>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<ReleaseModel>> {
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

    let result = update
        .filter(release::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: update release")?;
    match result.rows_affected {
        // MySQL may report zero for a no-op update. The identity re-read
        // distinguishes that from a delete without depending on backend
        // affected-row settings.
        0 | 1 => find_by_id(db, id).await,
        rows => anyhow::bail!("db: release update affected {rows} rows for id {id}"),
    }
}

/// Publish the draft `id`. `false` when there is no such draft any more: it was
/// published or deleted meanwhile.
pub async fn publish_draft(
    db: &DatabaseConnection,
    id: i64,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin publish release")?;
    let result = ReleaseEntity::update_many()
        .col_expr(release::Column::IsDraft, Expr::value(false))
        .col_expr(release::Column::UpdatedAt, Expr::value(updated_at))
        .filter(release::Column::Id.eq(id))
        .filter(release::Column::IsDraft.eq(true))
        .exec(&transaction)
        .await
        .context("db: publish release")?;
    crate::commit_transaction(transaction, "db: commit publish release").await?;
    Ok(result.rows_affected > 0)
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

/// Delete a release by ID. `Ok(false)` means no such row.
///
/// The caller's lookup and this `DELETE` are two statements: reporting
/// `rows_affected` is what stops a route from confirming a deletion that a
/// concurrent request had already performed.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin delete release")?;
    let result = ReleaseEntity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete release")?;
    crate::commit_transaction(transaction, "db: commit delete release").await?;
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
pub async fn list_assets(db: &DatabaseConnection, release_id: i64) -> Result<Vec<AssetModel>> {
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
pub async fn delete_asset_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin delete asset")?;
    let result = AssetEntity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete asset")?;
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

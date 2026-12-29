//! Taking leases away from a server that is gone (card_a103c0da4123).
//!
//! A lease is a token in a row, given back by whoever put it there. These are
//! for a holder that no longer can. Each says itself how it knows that: here is
//! only what has to become of the rows.

use anyhow::{Context, Result};
use sea_orm::prelude::DateTimeUtc;
use sea_orm::sea_query::{Expr, ExprTrait, SimpleExpr};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

use crate::entities::{lfs_object, mirror_sync_lease, oci_publication_lease, push_mirror};

/// Release every lease whose token begins with `tokens_begin`, which is that of
/// a server that is gone. Returns how many there were.
pub async fn release_of_server(db: &DatabaseConnection, tokens_begin: &str) -> Result<u64> {
    let removals = release_lfs(
        db,
        true,
        lfs_object::Column::PublisherToken
            .starts_with(tokens_begin)
            .and(super::lfs_object_ops::is_removing()),
    )
    .await?;
    let lfs = release_lfs(
        db,
        false,
        lfs_object::Column::PublisherToken.starts_with(tokens_begin),
    )
    .await?;
    Ok(removals
        + lfs
        + release_others(
            db,
            mirror_sync_lease::Column::Token.starts_with(tokens_begin),
            oci_publication_lease::Column::Token.starts_with(tokens_begin),
            push_mirror::Column::LeaseToken.starts_with(tokens_begin),
        )
        .await?)
}

/// Release every lease there is, for a server that nobody shares the database
/// with and that has not taken one yet. Returns how many there were.
///
/// One kind stays and runs out by itself: that of a stored LFS object. A
/// version that did not mark its removals may have deleted the bytes before it
/// died, and without its lease the row would promise them again.
pub async fn release_all(db: &DatabaseConnection) -> Result<u64> {
    let removals = release_lfs(db, true, super::lfs_object_ops::is_removing()).await?;
    let lfs = release_lfs(
        db,
        false,
        lfs_object::Column::PublisherToken
            .is_not_null()
            .and(lfs_object::Column::Uploaded.eq(false)),
    )
    .await?;
    Ok(removals
        + lfs
        + release_others(
            db,
            mirror_sync_lease::Column::Token.is_not_null(),
            oci_publication_lease::Column::Token.is_not_null(),
            push_mirror::Column::LeaseToken.is_not_null(),
        )
        .await?)
}

/// Clear the LFS leases `whose` names. Those of a removal leave a row that does
/// not promise its bytes: they may be gone.
async fn release_lfs(db: &DatabaseConnection, removal: bool, whose: SimpleExpr) -> Result<u64> {
    let mut release = lfs_object::Entity::update_many()
        .col_expr(
            lfs_object::Column::PublisherToken,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            lfs_object::Column::PublisherSince,
            Expr::value(Option::<DateTimeUtc>::None),
        );
    if removal {
        release = release.col_expr(lfs_object::Column::Uploaded, Expr::value(false));
    }
    Ok(release
        .filter(whose)
        .exec(db)
        .await
        .context("db: release the LFS leases of a server that is gone")?
        .rows_affected)
}

async fn release_others(
    db: &DatabaseConnection,
    mirrors: SimpleExpr,
    registry: SimpleExpr,
    push_mirrors: SimpleExpr,
) -> Result<u64> {
    let mirrors = mirror_sync_lease::Entity::delete_many()
        .filter(mirrors)
        .exec(db)
        .await
        .context("db: release the mirror leases of a server that is gone")?;
    let registry = oci_publication_lease::Entity::delete_many()
        .filter(registry)
        .exec(db)
        .await
        .context("db: release the registry leases of a server that is gone")?;
    let push_mirrors = push_mirror::Entity::update_many()
        .col_expr(
            push_mirror::Column::LeaseToken,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            push_mirror::Column::LeaseAcquiredAt,
            Expr::value(Option::<DateTimeUtc>::None),
        )
        .filter(push_mirrors)
        .exec(db)
        .await
        .context("db: release the push mirror leases of a server that is gone")?;
    Ok(mirrors.rows_affected + registry.rows_affected + push_mirrors.rows_affected)
}

//! Which pushes to agents' branches have been let run (card_6a3d63af7ea7).

use anyhow::{Context, Result};
use sea_orm::*;
use sha2::{Digest, Sha256};

use crate::entities::withheld_push::{self, Entity as WithheldPushEntity};

pub use crate::entities::withheld_push::Model as WithheldPush;

fn ref_key(ref_name: &str) -> String {
    Sha256::digest(ref_name.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What became of the push of `commit_sha` to `ref_name`; `None` when nobody
/// has let it run yet.
pub async fn find(
    db: &impl ConnectionTrait,
    repository_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<Option<WithheldPush>> {
    WithheldPushEntity::find()
        .filter(withheld_push::Column::RepositoryId.eq(repository_id))
        .filter(withheld_push::Column::CommitSha.eq(commit_sha))
        .filter(withheld_push::Column::RefKey.eq(ref_key(ref_name)))
        .one(db)
        .await
        .context("db: look for a withheld push that was let run")
}

/// Take it upon the caller to run the push of `commit_sha` to `ref_name`;
/// `false` when somebody else has.
///
/// The first write of the transaction that publishes the pipeline: a second
/// caller waits here until that one ends, and takes the push if it was rolled
/// back.
pub async fn claim(
    db: &impl ConnectionTrait,
    repository_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<bool> {
    use withheld_push::Column;
    let inserted = WithheldPushEntity::insert(withheld_push::ActiveModel {
        repository_id: Set(repository_id),
        commit_sha: Set(commit_sha.to_string()),
        ref_key: Set(ref_key(ref_name)),
        pipeline_id: Set(None),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    })
    .on_conflict(
        sea_query::OnConflict::columns([Column::RepositoryId, Column::CommitSha, Column::RefKey])
            // MySQL has no `DO NOTHING`; a no-op update of the key is its
            // spelling, and it reports the row as not inserted all the same.
            .do_nothing_on([Column::Id])
            .to_owned(),
    )
    .do_nothing()
    .exec(db)
    .await
    .context("db: claim a withheld push")?;
    match inserted {
        TryInsertResult::Inserted(_) => Ok(true),
        TryInsertResult::Conflicted => Ok(false),
        TryInsertResult::Empty => {
            anyhow::bail!("db: the claim of a withheld push unexpectedly carried no values")
        }
    }
}

/// Name the pipeline that was started for a push the caller has [claimed](claim).
pub async fn record_pipeline(
    db: &impl ConnectionTrait,
    repository_id: i64,
    ref_name: &str,
    commit_sha: &str,
    pipeline_id: i64,
) -> Result<()> {
    WithheldPushEntity::update_many()
        .col_expr(
            withheld_push::Column::PipelineId,
            sea_query::Expr::value(pipeline_id),
        )
        .filter(withheld_push::Column::RepositoryId.eq(repository_id))
        .filter(withheld_push::Column::CommitSha.eq(commit_sha))
        .filter(withheld_push::Column::RefKey.eq(ref_key(ref_name)))
        .exec(db)
        .await
        .context("db: name the pipeline of a withheld push")?;
    Ok(())
}

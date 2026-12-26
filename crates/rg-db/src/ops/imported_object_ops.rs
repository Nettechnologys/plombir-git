//! Database operations for the record of what an import brought.

use std::collections::HashSet;

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::imported_object::{self, ActiveModel, Entity, Model as ImportedObject};
use crate::entities::{issue, pull_request, release};
use crate::exact;

/// The kinds of object an import keeps a record of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Issue,
    PullRequest,
    Release,
}

impl ObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pull_request",
            Self::Release => "release",
        }
    }
}

/// A repository on another server, as seen from the one it is imported into.
#[derive(Debug, Clone, Copy)]
pub struct SourceRepository<'a> {
    pub repo_id: i64,
    pub origin: &'a str,
    pub source_repo_id: i64,
}

impl SourceRepository<'_> {
    fn objects(&self, kind: ObjectKind) -> Condition {
        Condition::all()
            .add(imported_object::Column::RepoId.eq(self.repo_id))
            .add(imported_object::Column::Origin.eq(self.origin))
            .add(imported_object::Column::SourceRepoId.eq(self.source_repo_id))
            .add(imported_object::Column::Kind.eq(kind.as_str()))
    }
}

/// Every record of `kind` an import from `source` left whose object is still
/// here. One that was deleted since is not here any more.
pub async fn brought(
    db: &impl ConnectionTrait,
    source: &SourceRepository<'_>,
    kind: ObjectKind,
) -> Result<Vec<ImportedObject>> {
    let records = Entity::find()
        .filter(source.objects(kind))
        .filter(imported_object::Column::LocalId.is_not_null())
        .all(db)
        .await
        .context("db: list imported objects")?;
    let here = match kind {
        ObjectKind::Issue => {
            issue::Entity::find()
                .select_only()
                .column(issue::Column::Id)
                .filter(issue::Column::RepoId.eq(source.repo_id))
                .into_tuple::<i64>()
                .all(db)
                .await
        }
        ObjectKind::PullRequest => {
            pull_request::Entity::find()
                .select_only()
                .column(pull_request::Column::Id)
                .filter(pull_request::Column::RepoId.eq(source.repo_id))
                .into_tuple::<i64>()
                .all(db)
                .await
        }
        ObjectKind::Release => {
            release::Entity::find()
                .select_only()
                .column(release::Column::Id)
                .filter(release::Column::RepoId.eq(source.repo_id))
                .into_tuple::<i64>()
                .all(db)
                .await
        }
    }
    .context("db: list the ids of what was imported")?
    .into_iter()
    .collect::<HashSet<_>>();
    Ok(records
        .into_iter()
        .filter(|record| record.local_id.is_some_and(|id| here.contains(&id)))
        .collect())
}

/// The record of `source_id`, if there is one.
pub async fn find(
    db: &impl ConnectionTrait,
    source: &SourceRepository<'_>,
    kind: ObjectKind,
    source_id: &str,
) -> Result<Option<ImportedObject>> {
    Entity::find()
        .filter(source.objects(kind))
        .filter(exact::eq(
            db.get_database_backend(),
            imported_object::Column::SourceId,
            source_id,
        ))
        .one(db)
        .await
        .context("db: find an imported object")
}

/// Take up the record of `source_id`, making it if there is none, and return
/// its id. It is unfinished until [`finish`].
///
/// Always a write, and meant to be the first statement of the transaction that
/// writes the object: SQLite then takes its write lock before anything is read.
pub async fn begin(
    db: &impl ConnectionTrait,
    source: &SourceRepository<'_>,
    kind: ObjectKind,
    source_id: &str,
) -> Result<i64> {
    Entity::update_many()
        .col_expr(imported_object::Column::Complete, Expr::value(false))
        .filter(source.objects(kind))
        .filter(exact::eq(
            db.get_database_backend(),
            imported_object::Column::SourceId,
            source_id,
        ))
        .exec(db)
        .await
        .context("db: take up an imported object")?;
    if let Some(record) = find(db, source, kind, source_id).await? {
        return Ok(record.id);
    }
    let record = ActiveModel {
        id: NotSet,
        repo_id: Set(source.repo_id),
        origin: Set(source.origin.to_string()),
        source_repo_id: Set(source.source_repo_id),
        kind: Set(kind.as_str().to_string()),
        source_id: Set(source_id.to_string()),
        local_id: Set(None),
        complete: Set(false),
        branch: Set(None),
        branch_sha: Set(None),
    }
    .insert(db)
    .await
    .context("db: record an imported object")?;
    Ok(record.id)
}

/// Say which row the object became, and whether all of it is here.
pub async fn finish(
    db: &impl ConnectionTrait,
    id: i64,
    local_id: i64,
    complete: bool,
) -> Result<()> {
    let written = Entity::update_many()
        .col_expr(imported_object::Column::LocalId, Expr::value(local_id))
        .col_expr(imported_object::Column::Complete, Expr::value(complete))
        .filter(imported_object::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: finish an imported object")?;
    anyhow::ensure!(
        written.rows_affected == 1,
        "the record of imported object {id} is gone"
    );
    Ok(())
}

/// Write down that the branch `branch` is about to be made at `sha` for the
/// head of the pull request `source_id`, which has no row yet.
pub async fn intend_branch(
    db: &impl ConnectionTrait,
    source: &SourceRepository<'_>,
    source_id: &str,
    branch: &str,
    sha: &str,
) -> Result<()> {
    let id = begin(db, source, ObjectKind::PullRequest, source_id).await?;
    Entity::update_many()
        .col_expr(imported_object::Column::LocalId, Expr::value(None::<i64>))
        .col_expr(imported_object::Column::Branch, Expr::value(branch))
        .col_expr(imported_object::Column::BranchSha, Expr::value(sha))
        .filter(imported_object::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: record the branch of an imported pull request")?;
    Ok(())
}

/// Drop the record of a pull request that was not written.
pub async fn forget_unwritten(
    db: &impl ConnectionTrait,
    source: &SourceRepository<'_>,
    source_id: &str,
) -> Result<()> {
    Entity::delete_many()
        .filter(source.objects(ObjectKind::PullRequest))
        .filter(exact::eq(
            db.get_database_backend(),
            imported_object::Column::SourceId,
            source_id,
        ))
        .filter(imported_object::Column::LocalId.is_null())
        .exec(db)
        .await
        .context("db: drop the record of an imported pull request")?;
    Ok(())
}

/// Whether an import has claimed `branch` of `repo_id` for a pull request it
/// has not written yet.
pub async fn is_claimed_branch(
    db: &impl ConnectionTrait,
    repo_id: i64,
    branch: &str,
) -> Result<bool> {
    let claims = Entity::find()
        .filter(imported_object::Column::RepoId.eq(repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            imported_object::Column::Branch,
            branch,
        ))
        .filter(imported_object::Column::LocalId.is_null())
        .count(db)
        .await
        .context("db: look up the imports that claim a branch")?;
    Ok(claims > 0)
}

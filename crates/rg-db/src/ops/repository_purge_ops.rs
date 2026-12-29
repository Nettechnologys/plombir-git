//! What is left in the database of repositories whose rows are gone.
//!
//! An account takes the rows of its repositories along (`repositories.owner_id`),
//! and with them everything that has a foreign key to a repository. Not all has
//! one ([`EVERYTHING`]). The transaction that deletes the account names the
//! repositories in `repository_purges`; then [`delete_portion`] is called until
//! nothing is left, and [`finish`] takes the name off.
//!
//! All of it goes by the number of the repository. Until its name is off, no new
//! repository gets that number ([`is_named`]): a database that has lost its count,
//! as one put together from copies of its tables may have, would give it out again.

use anyhow::{Context, Result};
use sea_orm::sea_query::{ExprTrait, SelectStatement, SimpleExpr};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, QueryTrait, Select,
};

use crate::entities::{
    artifact, issue, issue_comment, lfs_object, milestone, notification, oci_blob, oci_manifest,
    oci_repository, oci_tag, oci_upload, package, package_file, package_registry, package_version,
    pipeline, pipeline_job, pipeline_stage, protected_branch, pull_request, repository,
    repository_purge, review_comment, wiki_page, wiki_revision,
};

/// How many names go in one statement.
const NAMES_AT_ONCE: usize = 500;

/// Name the repositories that are about to go with the account `owner_id`, in
/// the transaction that deletes it.
pub(crate) async fn record_of_account(
    transaction: &DatabaseTransaction,
    owner_id: i64,
) -> Result<()> {
    let repositories: Vec<i64> = repository::Entity::find()
        .select_only()
        .column(repository::Column::Id)
        .filter(repository::Column::OwnerId.eq(owner_id))
        .order_by_asc(repository::Column::Id)
        .into_tuple()
        .all(transaction)
        .await
        .context("db: list the repositories that go with an account")?;
    let created_at = chrono::Utc::now();
    for names in repositories.chunks(NAMES_AT_ONCE) {
        repository_purge::Entity::insert_many(names.iter().map(|repo_id| {
            repository_purge::ActiveModel {
                repo_id: Set(*repo_id),
                created_at: Set(created_at),
            }
        }))
        .exec_without_returning(transaction)
        .await
        .context("db: name the repositories that go with an account")?;
    }
    Ok(())
}

/// The repositories something may be left of, the longest waiting first.
pub async fn pending(db: &DatabaseConnection) -> Result<Vec<i64>> {
    repository_purge::Entity::find()
        .select_only()
        .column(repository_purge::Column::RepoId)
        .order_by_asc(repository_purge::Column::CreatedAt)
        .order_by_asc(repository_purge::Column::RepoId)
        .into_tuple()
        .all(db)
        .await
        .context("db: list the repositories to purge")
}

/// Whether `repo_id` is still to be purged, as the transaction that has just given
/// this number to a new repository sees it.
pub(crate) async fn is_named(transaction: &DatabaseTransaction, repo_id: i64) -> Result<bool> {
    let name = repository_purge::Entity::find_by_id(repo_id)
        .one(transaction)
        .await
        .context("db: look for a repository to purge")?;
    Ok(name.is_some())
}

/// Whether there is a repository `repo_id`, a deleted one of an account that stays
/// included. Nothing of it is to be purged then.
pub async fn is_there(db: &DatabaseConnection, repo_id: i64) -> Result<bool> {
    let found = repository::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("db: look for a repository that should be gone")?;
    Ok(found.is_some())
}

/// A kind of row that nothing takes along with the repository it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Left {
    IssueComments,
    Issues,
    ReviewComments,
    PullRequests,
    Notifications,
    Milestones,
    WikiRevisions,
    WikiPages,
    ProtectedBranches,
    Jobs,
    Stages,
    Pipelines,
    PackageFiles,
    PackageVersions,
    Packages,
    PackageRegistries,
    ImageTags,
    ImageManifests,
    ImageLayers,
    ImageUploads,
    ImageRepositories,
    LfsObjects,
}

/// All of them, in the order they are to go.
///
/// What names others goes after them, as they are found through it. Comments go
/// before what they were written on, although that would take them along by
/// foreign key, as it does labels, reviews, reactions and logged time: one issue
/// with a long discussion would be one long transaction. So do the revisions of a
/// wiki page.
///
/// None of these rows is needed to find a file. The deletion of a repository
/// takes its packages, images and LFS objects by the name they are stored under,
/// and whoever cleans up later passes over a repository that is gone. The rows of
/// CI artifacts are, and they are not here but in [`artifacts`]. They have to go
/// first.
pub const EVERYTHING: [Left; 22] = [
    Left::IssueComments,
    Left::Issues,
    Left::ReviewComments,
    Left::PullRequests,
    Left::Notifications,
    Left::Milestones,
    Left::WikiRevisions,
    Left::WikiPages,
    Left::ProtectedBranches,
    Left::Jobs,
    Left::Stages,
    Left::Pipelines,
    Left::PackageFiles,
    Left::PackageVersions,
    Left::Packages,
    Left::PackageRegistries,
    Left::ImageTags,
    Left::ImageManifests,
    Left::ImageLayers,
    Left::ImageUploads,
    Left::ImageRepositories,
    Left::LfsObjects,
];

/// How many jobs go at once at most: each takes its whole log along.
const JOBS_AT_ONCE: u64 = 20;

/// The ids of the rows of `E` that `of` holds for.
fn ids_of<E: EntityTrait>(id: E::Column, of: SimpleExpr) -> SelectStatement {
    let ids = E::find().select_only().column(id).filter(of);
    ids.into_query()
}

fn stages_of(repo_id: i64) -> SelectStatement {
    let pipelines =
        ids_of::<pipeline::Entity>(pipeline::Column::Id, pipeline::Column::RepoId.eq(repo_id));
    ids_of::<pipeline_stage::Entity>(
        pipeline_stage::Column::Id,
        pipeline_stage::Column::PipelineId.in_subquery(pipelines),
    )
}

/// Delete up to `limit` rows of the kind `left` of `repo_id`, and say whether
/// there may be more of them.
///
/// Each portion is a statement of its own. Two callers at once do no harm.
pub async fn delete_portion(
    db: &DatabaseConnection,
    repo_id: i64,
    left: Left,
    limit: u64,
) -> Result<bool> {
    // The ids of the rows of a table that say they are of the repository.
    macro_rules! of_repository {
        ($table:ident) => {
            ids_of::<$table::Entity>($table::Column::Id, $table::Column::RepoId.eq(repo_id))
        };
    }
    macro_rules! delete {
        ($table:ident where $of:expr) => {
            delete!($table where $of, limit)
        };
        ($table:ident where $of:expr, $limit:expr) => {
            delete_some(db, $table::Entity::find().filter($of), $table::Column::Id, $limit).await
        };
    }
    let packages = || {
        ids_of::<package::Entity>(
            package::Column::Id,
            package::Column::PackageRegistryId.in_subquery(of_repository!(package_registry)),
        )
    };
    match left {
        Left::IssueComments => delete!(issue_comment
            where issue_comment::Column::IssueId.in_subquery(of_repository!(issue))),
        Left::Issues => delete!(issue where issue::Column::RepoId.eq(repo_id)),
        Left::ReviewComments => delete!(review_comment
            where review_comment::Column::PrId.in_subquery(of_repository!(pull_request))),
        Left::PullRequests => delete!(pull_request where pull_request::Column::RepoId.eq(repo_id)),
        // They quote the titles of the threads, and open a page that is not there.
        Left::Notifications => delete!(notification
            where notification::Column::RepoId.eq(repo_id)
                .and(notification::Column::SubjectId.is_not_null())),
        Left::Milestones => delete!(milestone where milestone::Column::RepoId.eq(repo_id)),
        Left::WikiRevisions => delete!(wiki_revision
            where wiki_revision::Column::WikiPageId.in_subquery(of_repository!(wiki_page))),
        Left::WikiPages => delete!(wiki_page where wiki_page::Column::RepoId.eq(repo_id)),
        Left::ProtectedBranches => {
            delete!(protected_branch where protected_branch::Column::RepoId.eq(repo_id))
        }
        Left::Jobs => delete!(pipeline_job
            where pipeline_job::Column::StageId.in_subquery(stages_of(repo_id)),
            Ord::min(limit, JOBS_AT_ONCE)),
        Left::Stages => delete!(pipeline_stage
            where pipeline_stage::Column::PipelineId.in_subquery(of_repository!(pipeline))),
        Left::Pipelines => delete!(pipeline where pipeline::Column::RepoId.eq(repo_id)),
        Left::PackageFiles => delete!(package_file
        where package_file::Column::VersionId.in_subquery(ids_of::<package_version::Entity>(
            package_version::Column::Id,
            package_version::Column::PackageId.in_subquery(packages()),
        ))),
        Left::PackageVersions => {
            delete!(package_version where package_version::Column::PackageId.in_subquery(packages()))
        }
        Left::Packages => delete!(package
            where package::Column::PackageRegistryId.in_subquery(of_repository!(package_registry))),
        Left::PackageRegistries => {
            delete!(package_registry where package_registry::Column::RepoId.eq(repo_id))
        }
        Left::ImageTags => delete!(oci_tag
            where oci_tag::Column::OciRepositoryId.in_subquery(of_repository!(oci_repository))),
        Left::ImageManifests => delete!(oci_manifest
            where oci_manifest::Column::OciRepositoryId
                .in_subquery(of_repository!(oci_repository))),
        Left::ImageLayers => delete!(oci_blob
            where oci_blob::Column::OciRepositoryId.in_subquery(of_repository!(oci_repository))),
        Left::ImageUploads => delete!(oci_upload
            where oci_upload::Column::OciRepositoryId.in_subquery(of_repository!(oci_repository))),
        Left::ImageRepositories => {
            delete!(oci_repository where oci_repository::Column::RepoId.eq(repo_id))
        }
        Left::LfsObjects => delete!(lfs_object where lfs_object::Column::RepoId.eq(repo_id)),
    }
}

/// Up to `limit` artifacts of the jobs of `repo_id` past the one with the id
/// `after`, each with where its file is.
pub async fn artifacts(
    db: &DatabaseConnection,
    repo_id: i64,
    after: i64,
    limit: u64,
) -> Result<Vec<(i64, String)>> {
    use artifact::{Column, Entity};
    let jobs = ids_of::<pipeline_job::Entity>(
        pipeline_job::Column::Id,
        pipeline_job::Column::StageId.in_subquery(stages_of(repo_id)),
    );
    Entity::find()
        .select_only()
        .column(Column::Id)
        .column(Column::FilePath)
        .filter(Column::JobId.in_subquery(jobs))
        .filter(Column::Id.gt(after))
        .order_by_asc(Column::Id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
        .context("db: list the artifacts a deleted repository left")
}

/// Delete the rows of artifacts whose files are gone.
pub async fn delete_artifacts(db: &DatabaseConnection, ids: &[i64]) -> Result<()> {
    delete_these::<artifact::Entity>(db, artifact::Column::Id, ids).await
}

async fn delete_some<E: EntityTrait>(
    db: &DatabaseConnection,
    these: Select<E>,
    id: E::Column,
    limit: u64,
) -> Result<bool> {
    let ids: Vec<i64> = these
        .select_only()
        .column(id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
        .context("db: list what a deleted repository left")?;
    delete_these::<E>(db, id, &ids).await?;
    Ok(!ids.is_empty())
}

async fn delete_these<E: EntityTrait>(
    db: &DatabaseConnection,
    id: E::Column,
    ids: &[i64],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    crate::contention::retry_transaction("delete what a repository left", || async move {
        E::delete_many()
            .filter(id.is_in(ids.iter().copied()))
            .exec(db)
            .await
            .context("db: delete what a repository left")?;
        Ok(())
    })
    .await
}

/// Nothing is left to do for `repo_id`.
pub async fn finish(db: &DatabaseConnection, repo_id: i64) -> Result<()> {
    repository_purge::Entity::delete_by_id(repo_id)
        .exec(db)
        .await
        .context("db: finish the purge of a repository")?;
    Ok(())
}

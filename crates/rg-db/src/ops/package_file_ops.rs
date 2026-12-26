use crate::entities::{
    package, package_file, package_file::Entity as PackageFile, package_registry, package_version,
};
use crate::exact;
use anyhow::Context;
use sea_orm::*;

/// The digests of a stored file, as the package protocols ask for them.
///
/// Each field is lowercase hex, or `None` when the caller does not have that
/// digest — a metadata route then omits the field instead of publishing
/// another algorithm's value under its name.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileDigests<'a> {
    pub sha256: Option<&'a str>,
    pub sha1: Option<&'a str>,
    pub sha512: Option<&'a str>,
}

/// Create a new package file entry.
pub async fn create(
    db: &impl ConnectionTrait,
    version_id: i64,
    filename: &str,
    size: i64,
    digests: FileDigests<'_>,
    storage_path: &str,
) -> Result<package_file::Model, DbErr> {
    use package_file::ActiveModel;
    let now = chrono::Utc::now();

    let f = ActiveModel {
        id: sea_orm::NotSet,
        version_id: Set(version_id),
        filename: Set(filename.to_string()),
        size: Set(size),
        sha256: Set(digests.sha256.map(|s| s.to_string())),
        sha1: Set(digests.sha1.map(|s| s.to_string())),
        sha512: Set(digests.sha512.map(|s| s.to_string())),
        storage_path: Set(storage_path.to_string()),
        created_at: Set(now),
    };

    f.insert(db).await
}

/// Check whether durable metadata owns an exact package blob key.
///
/// Startup recovery is the only caller. Package publication writes a
/// request-private UUID key before committing its file row, so recovery must
/// prove that exact row absent before it may delete an interrupted publication.
pub async fn exists_by_storage_path(
    db: &DatabaseConnection,
    storage_path: &str,
) -> anyhow::Result<bool> {
    let named = exact::eq(
        db.get_database_backend(),
        package_file::Column::StoragePath,
        storage_path,
    );
    Ok(crate::find_decided::<PackageFile>(db, named)
        .await
        .context("db: find package file by storage path")?
        .is_some())
}

/// List all files for a package version.
pub async fn list_by_version(
    db: &DatabaseConnection,
    version_id: i64,
) -> Result<Vec<package_file::Model>, DbErr> {
    PackageFile::find()
        .filter(package_file::Column::VersionId.eq(version_id))
        .all(db)
        .await
}

/// List all files of several versions, those of one version in the order they
/// were added.
pub async fn list_by_versions(
    db: &impl ConnectionTrait,
    version_ids: &[i64],
) -> Result<Vec<package_file::Model>, DbErr> {
    let mut files = Vec::new();
    // A database takes only so many parameters in one statement.
    for ids in version_ids.chunks(500) {
        files.extend(
            PackageFile::find()
                .filter(package_file::Column::VersionId.is_in(ids.iter().copied()))
                .order_by_asc(package_file::Column::Id)
                .all(db)
                .await?,
        );
    }
    Ok(files)
}

/// The versions of a registry's packages that hold a file called `filename`.
///
/// A gem is asked for by its file name alone, whatever package it is in.
pub async fn versions_holding(
    db: &impl ConnectionTrait,
    registry_id: i64,
    filename: &str,
) -> Result<Vec<package_version::Model>, DbErr> {
    let packages = package::Entity::find()
        .select_only()
        .column(package::Column::Id)
        .filter(package::Column::PackageRegistryId.eq(registry_id))
        .into_query();
    let holders = PackageFile::find()
        .select_only()
        .column(package_file::Column::VersionId)
        .filter(exact::eq(
            db.get_database_backend(),
            package_file::Column::Filename,
            filename,
        ))
        .into_query();
    package_version::Entity::find()
        .filter(package_version::Column::PackageId.in_subquery(packages))
        .filter(package_version::Column::Id.in_subquery(holders))
        .order_by_asc(package_version::Column::Id)
        .all(db)
        .await
}

/// The versions of every package `repo_id` publishes, as a subquery:
/// repo → package_registry → packages → package_versions.
fn version_ids_of_repo(repo_id: i64) -> sea_query::SelectStatement {
    let registry_ids = package_registry::Entity::find()
        .select_only()
        .column(package_registry::Column::Id)
        .filter(package_registry::Column::RepoId.eq(repo_id))
        .into_query();
    let package_ids = package::Entity::find()
        .select_only()
        .column(package::Column::Id)
        .filter(package::Column::PackageRegistryId.in_subquery(registry_ids))
        .into_query();
    package_version::Entity::find()
        .select_only()
        .column(package_version::Column::Id)
        .filter(package_version::Column::PackageId.in_subquery(package_ids))
        .into_query()
}

/// Every package-file storage path owned by `repo_id`, walked
/// repo → package_registry → packages → package_versions → package_files.
///
/// Repository deletion needs this because rows written before the blob-storage
/// migration hold an absolute filesystem path instead of a key: those bytes sit
/// outside the `packages/<owner>/<repo>` prefix the deletion moves, so the only
/// way from a repository to them is through the database. Ownership is read out
/// of the rows rather than guessed from the shape of the path — the caller
/// decides which of the returned paths are pre-migration ones.
///
/// One statement, the ownership walk nested as subqueries, for the same reason
/// [`crate::ops::pipeline_ops::list_job_ids_by_repo`] is: carrying id lists
/// between round-trips bound every id as a parameter, and a registry with a
/// long publishing history outgrows PostgreSQL's 65 535-parameter ceiling —
/// failing the deletion of exactly the repositories with the most to clean up.
pub async fn list_storage_paths_by_repo(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<String>, DbErr> {
    PackageFile::find()
        .select_only()
        .column(package_file::Column::StoragePath)
        .filter(package_file::Column::VersionId.in_subquery(version_ids_of_repo(repo_id)))
        .into_tuple()
        .all(db)
        .await
}

/// The id and storage path of every package file `repo_id` holds, walked as in
/// [`list_storage_paths_by_repo`].
pub async fn list_storage_paths_with_ids_by_repo(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<(i64, String)>, DbErr> {
    PackageFile::find()
        .select_only()
        .column(package_file::Column::Id)
        .column(package_file::Column::StoragePath)
        .filter(package_file::Column::VersionId.in_subquery(version_ids_of_repo(repo_id)))
        .order_by_asc(package_file::Column::Id)
        .into_tuple()
        .all(db)
        .await
}

/// The files recorded under exactly `storage_path`.
pub async fn ids_at_storage_path(
    db: &DatabaseConnection,
    storage_path: &str,
) -> Result<Vec<i64>, DbErr> {
    PackageFile::find()
        .select_only()
        .column(package_file::Column::Id)
        .filter(exact::eq(
            db.get_database_backend(),
            package_file::Column::StoragePath,
            storage_path,
        ))
        .into_tuple()
        .all(db)
        .await
}

/// Point a file row at the key its bytes live under, unless the row has come to
/// name another key than `recorded` in the meantime. Answers whether it did.
pub async fn replace_storage_path(
    db: &DatabaseConnection,
    id: i64,
    recorded: &str,
    storage_path: &str,
) -> Result<bool, DbErr> {
    Ok(PackageFile::update_many()
        .col_expr(
            package_file::Column::StoragePath,
            sea_query::Expr::value(storage_path.to_string()),
        )
        .filter(package_file::Column::Id.eq(id))
        .filter(exact::eq(
            db.get_database_backend(),
            package_file::Column::StoragePath,
            recorded,
        ))
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

/// How many package files `repo_id` holds, and how many bytes they declare.
///
/// The walk is repo → registry → packages → versions → files, as in
/// [`list_storage_paths_by_repo`], ending in one `COUNT`/`SUM`.
pub async fn repo_usage(db: &DatabaseConnection, repo_id: i64) -> anyhow::Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        PackageFile::find()
            .filter(package_file::Column::VersionId.in_subquery(version_ids_of_repo(repo_id))),
        package_file::Column::Id,
        package_file::Column::Size,
        "db: sum the package files of a repository",
    )
    .await
}

/// Delete all files for a version.
///
/// Takes any connection, not just the pool: a version delete has to remove the
/// file rows and the version row as one statement pair, or a failure between
/// them leaves a live version whose files are gone.
pub async fn delete_by_version(db: &impl ConnectionTrait, version_id: i64) -> Result<u64, DbErr> {
    let result = PackageFile::delete_many()
        .filter(package_file::Column::VersionId.eq(version_id))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

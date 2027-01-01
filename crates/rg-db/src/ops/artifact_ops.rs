//! Database operations for CI artifacts.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sea_orm::*;

use crate::entities::artifact::{ActiveModel, Column, Entity as ArtifactEntity, Model as Artifact};
use crate::far_date::FarDate;

/// Create a new artifact record. An error that is not
/// [`crate::CommitOutcomeUnknown`] leaves no row.
pub async fn create_artifact(
    db: &DatabaseConnection,
    job_id: i64,
    name: &str,
    file_path: &str,
    size: i64,
    sha256: Option<String>,
    expires_at: Option<DateTime<Utc>>,
) -> Result<Artifact> {
    let now = Utc::now();
    let active_model = ActiveModel {
        id: NotSet,
        job_id: Set(job_id),
        name: Set(name.to_string()),
        file_path: Set(file_path.to_string()),
        size: Set(size),
        created_at: Set(now),
        expires_at: Set(expires_at.map(FarDate::from)),
        sha256: Set(sha256),
    };

    let transaction = db.begin().await.context("db: begin create artifact")?;
    let created = active_model
        .insert(&transaction)
        .await
        .context("db: create artifact")?;
    crate::commit_transaction(transaction, "db: commit create artifact").await?;
    Ok(created)
}

/// What [`create_artifact_if_job_running`] came to.
#[derive(Debug)]
pub enum Publication {
    Created(Artifact),
    /// The job was canceled, settled, or superseded by a newer attempt.
    NotRunning,
    /// The job has as many artifacts as it may have.
    TooMany,
}

/// Create a new artifact record only if `job_id` is still running at
/// `expected_attempt` and has fewer than `most` artifacts — verified under an
/// exclusive lock on the `pipeline_jobs` row inside the same transaction as the
/// insert.
///
/// The write-first `UPDATE` on `pipeline_jobs` acquires the row lock on
/// PostgreSQL/MySQL/MariaDB and immediately upgrades SQLite to a write lock
/// before reading, serializing cleanly against `requeue_job`, `cancel_pipeline`,
/// and `finish_job` on every backend, and against the other artifacts of the job,
/// so that no two of them take the last place.
#[allow(clippy::too_many_arguments)]
pub async fn create_artifact_if_job_running(
    db: &DatabaseConnection,
    job_id: i64,
    expected_attempt: i64,
    name: &str,
    file_path: &str,
    size: i64,
    sha256: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    most: u64,
) -> Result<Publication> {
    let now = Utc::now();
    let transaction = db.begin().await.context("db: begin create artifact")?;
    if !lock_running_attempt(&transaction, job_id, expected_attempt).await? {
        transaction
            .rollback()
            .await
            .context("db: roll back stale artifact publication")?;
        return Ok(Publication::NotRunning);
    }
    if count_by_job(&transaction, job_id).await? >= most {
        transaction
            .rollback()
            .await
            .context("db: roll back an artifact publication over the limit")?;
        return Ok(Publication::TooMany);
    }

    let active_model = ActiveModel {
        id: NotSet,
        job_id: Set(job_id),
        name: Set(name.to_string()),
        file_path: Set(file_path.to_string()),
        size: Set(size),
        created_at: Set(now),
        expires_at: Set(expires_at.map(FarDate::from)),
        sha256: Set(sha256),
    };
    let created = active_model
        .insert(&transaction)
        .await
        .context("db: create artifact")?;
    crate::commit_transaction(transaction, "db: commit create artifact").await?;
    Ok(Publication::Created(created))
}

/// List expired artifacts owned by `job_id` so requeue/retry cleanup can retire
/// their blobs and rows immediately and free repository quota before the next
/// attempt starts.
pub async fn list_expired_by_job(db: &DatabaseConnection, job_id: i64) -> Result<Vec<Artifact>> {
    let now = FarDate::bound(db.get_database_backend(), Utc::now());
    ArtifactEntity::find()
        .filter(Column::JobId.eq(job_id))
        .filter(Column::ExpiresAt.is_not_null())
        .filter(Column::ExpiresAt.lte(now))
        .all(db)
        .await
        .context("db: list expired artifacts of a job")
}

/// Check whether durable metadata owns an exact artifact blob key.
///
/// Startup recovery is the only caller. Artifact publication writes a
/// request-private UUID key before inserting its row, so recovery must prove
/// that exact row absent before it may delete an interrupted publication.
pub async fn exists_by_file_path(db: &DatabaseConnection, file_path: &str) -> Result<bool> {
    let named = Condition::all().add(Column::FilePath.eq(file_path));
    Ok(crate::find_decided::<ArtifactEntity>(db, named)
        .await
        .context("db: find artifact by file path")?
        .is_some())
}

/// Where the files of a job's artifacts are, as their rows say: the key of a blob,
/// or in the rows of old versions a path under the repository root of then.
pub async fn list_file_paths(db: &DatabaseConnection, job_id: i64) -> Result<Vec<String>> {
    ArtifactEntity::find()
        .select_only()
        .column(Column::FilePath)
        .filter(Column::JobId.eq(job_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: list the files of a job's artifacts")
}

/// List artifacts by pipeline ID. The rows of its jobs stay where they are: with
/// their logs they can be megabytes each.
pub async fn list_by_pipeline(db: &DatabaseConnection, pipeline_id: i64) -> Result<Vec<Artifact>> {
    use crate::entities::{pipeline_job, pipeline_stage};

    let stages = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_query();
    let jobs = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(pipeline_job::Column::StageId.in_subquery(stages))
        .into_query();
    ArtifactEntity::find()
        .filter(Column::JobId.in_subquery(jobs))
        .filter(
            Condition::any()
                .add(Column::ExpiresAt.is_null())
                .add(Column::ExpiresAt.gt(FarDate::bound(db.get_database_backend(), Utc::now()))),
        )
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .all(db)
        .await
        .context("db: list artifacts by pipeline")
}

/// Count non-expired artifacts published by `job_id`.
pub async fn count_by_job(db: &impl ConnectionTrait, job_id: i64) -> Result<u64> {
    ArtifactEntity::find()
        .filter(Column::JobId.eq(job_id))
        .filter(
            Condition::any()
                .add(Column::ExpiresAt.is_null())
                .add(Column::ExpiresAt.gt(FarDate::bound(db.get_database_backend(), Utc::now()))),
        )
        .count(db)
        .await
        .context("db: count artifacts of a job")
}

/// Immediately expire every still-live artifact published by an interrupted
/// attempt of `job_id`.
///
/// Called inside the same transaction that hands a job back to the queue (and
/// when steps reset before a new attempt starts) so the retry starts with an
/// empty artifact slate and full per-job quota while leaving the rows in place
/// for the existing expired-artifact retention sweep to retire their blobs
/// safely. Completed jobs (including failed ones whose artifacts downstream
/// `if: always()` jobs read) never call this.
pub async fn expire_by_job(db: &impl ConnectionTrait, job_id: i64) -> Result<u64> {
    let now = FarDate::bound(db.get_database_backend(), Utc::now());
    let updated = ArtifactEntity::update_many()
        .filter(Column::JobId.eq(job_id))
        .filter(
            Condition::any()
                .add(Column::ExpiresAt.is_null())
                .add(Column::ExpiresAt.gt(now)),
        )
        .col_expr(
            Column::ExpiresAt,
            sea_query::Expr::value(Some(FarDate::LOST)),
        )
        .exec(db)
        .await
        .context("db: expire artifacts of an interrupted job attempt")?;
    Ok(updated.rows_affected)
}

/// Name of a job in `pipeline_id` that already published a non-expired artifact
/// named `name`, excluding the newly committed row `exclude_artifact_id`.
///
/// Covers both another job and an earlier `actions/upload-artifact` step in the
/// same job so `overwrite: false` warns consistently on every duplicate name in
/// the pipeline.
pub async fn existing_job_with_artifact_name(
    db: &DatabaseConnection,
    pipeline_id: i64,
    exclude_artifact_id: i64,
    name: &str,
) -> Result<Option<String>> {
    use crate::entities::{pipeline_job, pipeline_stage};

    let stages = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_query();
    let jobs = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(pipeline_job::Column::StageId.in_subquery(stages))
        .into_query();
    let existing = ArtifactEntity::find()
        .filter(Column::JobId.in_subquery(jobs))
        .filter(Column::Id.ne(exclude_artifact_id))
        .filter(crate::exact::eq(
            db.get_database_backend(),
            Column::Name,
            name,
        ))
        .filter(
            Condition::any()
                .add(Column::ExpiresAt.is_null())
                .add(Column::ExpiresAt.gt(FarDate::bound(db.get_database_backend(), Utc::now()))),
        )
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .one(db)
        .await
        .context("db: check existing artifact name in pipeline")?;
    let Some(existing) = existing else {
        return Ok(None);
    };
    let job_name: Option<String> = pipeline_job::Entity::find_by_id(existing.job_id)
        .select_only()
        .column(pipeline_job::Column::Name)
        .into_tuple()
        .one(db)
        .await
        .context("db: fetch name of job owning duplicate artifact")?;
    Ok(job_name)
}

/// Get a single non-expired artifact by ID, only if it belongs to `pipeline_id`.
pub async fn get_in_pipeline(
    db: &DatabaseConnection,
    pipeline_id: i64,
    artifact_id: i64,
) -> Result<Option<Artifact>> {
    use crate::entities::{pipeline_job, pipeline_stage};

    let stages = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.eq(pipeline_id))
        .into_query();
    let jobs = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(pipeline_job::Column::StageId.in_subquery(stages))
        .into_query();
    ArtifactEntity::find_by_id(artifact_id)
        .filter(Column::JobId.in_subquery(jobs))
        .filter(
            Condition::any()
                .add(Column::ExpiresAt.is_null())
                .add(Column::ExpiresAt.gt(FarDate::bound(db.get_database_backend(), Utc::now()))),
        )
        .one(db)
        .await
        .context("db: get artifact in pipeline")
}

/// How many artifacts `repo_id`'s pipelines published, and how many bytes they
/// declare.
///
/// An artifact names its repository only through its job, stage and pipeline,
/// so the filter walks that chain as nested subqueries — one statement, no
/// per-pipeline round trips. Expired rows count: their archive occupies the
/// volume until the retention sweep retires it.
pub async fn repo_usage(db: &DatabaseConnection, repo_id: i64) -> Result<(u64, i64)> {
    use crate::entities::{pipeline, pipeline_job, pipeline_stage};

    let pipelines = pipeline::Entity::find()
        .select_only()
        .column(pipeline::Column::Id)
        .filter(pipeline::Column::RepoId.eq(repo_id))
        .into_query();
    let stages = pipeline_stage::Entity::find()
        .select_only()
        .column(pipeline_stage::Column::Id)
        .filter(pipeline_stage::Column::PipelineId.in_subquery(pipelines))
        .into_query();
    let jobs = pipeline_job::Entity::find()
        .select_only()
        .column(pipeline_job::Column::Id)
        .filter(pipeline_job::Column::StageId.in_subquery(stages))
        .into_query();
    super::aggregate::count_and_sum(
        db,
        ArtifactEntity::find().filter(Column::JobId.in_subquery(jobs)),
        Column::Id,
        Column::Size,
        "db: sum the CI artifacts of a repository",
    )
    .await
}

/// Get a single artifact by ID.
pub async fn get_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Artifact>> {
    ArtifactEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: get artifact by id")
}

/// Delete the row under the same job that supplied the authorized model.
pub async fn delete_by_id(db: &DatabaseConnection, artifact: &Artifact) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin delete artifact")?;
    let result = ArtifactEntity::delete_many()
        .filter(Column::Id.eq(artifact.id))
        .filter(Column::JobId.eq(artifact.job_id))
        .exec(&transaction)
        .await
        .context("db: delete artifact")?;
    crate::commit_transaction(transaction, "db: commit delete artifact").await?;
    Ok(result.rows_affected > 0)
}

pub async fn list_expired(db: &DatabaseConnection) -> Result<Vec<Artifact>> {
    ArtifactEntity::find()
        .filter(Column::ExpiresAt.is_not_null())
        .filter(Column::ExpiresAt.lte(FarDate::bound(db.get_database_backend(), Utc::now())))
        .all(db)
        .await
        .context("db: list expired artifacts")
}

pub(crate) async fn lock_running_attempt(
    transaction: &sea_orm::DatabaseTransaction,
    job_id: i64,
    expected_attempt: i64,
) -> Result<bool> {
    use crate::entities::pipeline_job;
    let now = Utc::now();
    let locked = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_id))
        .filter(pipeline_job::Column::Status.eq("running"))
        .filter(pipeline_job::Column::Attempt.eq(expected_attempt))
        .col_expr(
            pipeline_job::Column::UpdatedAt,
            sea_query::Expr::value(now.naive_utc()),
        )
        .exec(transaction)
        .await
        .context("db: lock running job for publication")?;
    Ok(locked.rows_affected == 1)
}

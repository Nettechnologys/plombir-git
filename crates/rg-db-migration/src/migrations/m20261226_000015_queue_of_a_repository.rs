//! The queue of a repository, by an index (card_50e3a84d1a54).
//!
//! A runner polls every three seconds for the pending jobs of its repository,
//! and a job knew its repository only through its stage and its pipeline: the
//! poll went through the pending jobs of every repository of the server.
//!
//! `pipeline_jobs.repo_id` is that repository, and
//! `idx_pipeline_jobs_repo_status (repo_id, status, id)` answers
//! `pipeline_ops::pending_jobs_page_query` in the order of the queue, so a page
//! of it stops reading once it is full. `id` is named although the engine may
//! keep it in the index anyway: PostgreSQL does not. `query_plan_tests` holds the
//! plan on SQLite; on a server put `EXPLAIN` in front of the statement on a table
//! of a real size.
//!
//! The column is filled for the jobs that have not finished. The others are never
//! queued again and there can be millions of them. It is no foreign key: the job
//! goes with its stage, which goes with the pipeline and the repository.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, create_index_if_absent, has_this_index};

const INDEX: &str = "idx_pipeline_jobs_repo_status";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let queue = Index::create()
            .col(PipelineJobs::RepoId)
            .col(PipelineJobs::Status)
            .col(PipelineJobs::Id)
            .to_owned();
        // Asked first: MySQL would keep the column of a migration refused later.
        has_this_index(manager, "pipeline_jobs", INDEX, &queue).await?;
        add_column_if_absent(
            manager,
            PipelineJobs::Table,
            ColumnDef::new(PipelineJobs::RepoId).big_integer().null(),
        )
        .await?;
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE pipeline_jobs SET repo_id = \
                   (SELECT pipelines.repo_id FROM pipeline_stages \
                      JOIN pipelines ON pipelines.id = pipeline_stages.pipeline_id \
                     WHERE pipeline_stages.id = pipeline_jobs.stage_id) \
                 WHERE repo_id IS NULL AND status IN \
                   ('pending', 'assigned', 'running', 'manual', 'waiting_approval')",
            )
            .await?;
        create_index_if_absent(manager, PipelineJobs::Table, INDEX, queue).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index("pipeline_jobs", INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(INDEX)
                        .table(PipelineJobs::Table)
                        .to_owned(),
                )
                .await?;
        }
        if manager.has_column("pipeline_jobs", "repo_id").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(PipelineJobs::Table)
                        .drop_column(PipelineJobs::RepoId)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    Id,
    RepoId,
    Status,
}

#[cfg(test)]
mod tests {
    use sea_orm::ConnectionTrait;

    use super::*;

    /// A job that can still be handed out gets its repository, in every status
    /// it can wait in; the finished ones, which can be millions, are left. A
    /// second start changes nothing, and the way back leaves the table as it was.
    #[tokio::test]
    async fn the_jobs_that_have_not_finished_get_their_repository() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("open a database");
        db.execute_unprepared(
            "CREATE TABLE pipelines (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL); \
             CREATE TABLE pipeline_stages (id BIGINT PRIMARY KEY, pipeline_id BIGINT NOT NULL); \
             CREATE TABLE pipeline_jobs \
               (id BIGINT PRIMARY KEY, stage_id BIGINT NOT NULL, status TEXT NOT NULL); \
             INSERT INTO pipelines VALUES (1, 7), (2, 8); \
             INSERT INTO pipeline_stages VALUES (10, 1), (20, 2); \
             INSERT INTO pipeline_jobs VALUES \
               (1, 10, 'pending'), (2, 20, 'assigned'), (3, 20, 'running'), (4, 10, 'manual'), \
               (5, 20, 'waiting_approval'), (6, 10, 'success'), (7, 20, 'canceled');",
        )
        .await
        .expect("seed");
        let manager = SchemaManager::new(&db);
        for _ in 0..2 {
            Migration.up(&manager).await.expect("migrate");
            let repositories: Vec<Option<i64>> = db
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT repo_id FROM pipeline_jobs ORDER BY id",
                ))
                .await
                .expect("read the jobs")
                .iter()
                .map(|row| row.try_get("", "repo_id").expect("repo_id"))
                .collect();
            let expected = [Some(7), Some(8), Some(8), Some(7), Some(8), None, None];
            assert_eq!(repositories, expected);
        }
        Migration.down(&manager).await.expect("migrate back");
        assert!(!manager
            .has_column("pipeline_jobs", "repo_id")
            .await
            .expect("look for the column"));
    }
}

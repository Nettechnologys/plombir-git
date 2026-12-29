//! Which attempt of a job is running, and what the ones before it left in its
//! log (card_787f94d4f679, card_874068a11b6d).
//!
//! A job handed back after its executor was lost runs again on the same row.
//!
//! - `attempt` counts the times it was handed out. It tells a report about the
//!   attempt that was interrupted from one about the attempt running now.
//! - `log_kept` is how many characters of the log earlier attempts wrote. An
//!   attempt replaces its own log when it ends, and nothing before this offset.
//! - `log_kept_bytes` is how much that is to store. There is a limit on it, and
//!   characters are not a measure of it.
//!
//! A job that has not finished and is, or was, with an executor counts as its
//! first attempt. The finished ones keep 0: none of them is handed out again (a
//! retry makes jobs of its own), there can be millions of them, and to rewrite
//! them all would lock the table at the start of the server.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut columns = [
            PipelineJobs::Attempt,
            PipelineJobs::LogKept,
            PipelineJobs::LogKeptBytes,
        ]
        .map(|column| {
            ColumnDef::new(column)
                .big_integer()
                .not_null()
                .default(0)
                .to_owned()
        });
        // All of them are looked for before the first one is added: a refusal
        // leaves the database as it was.
        for column in &columns {
            has_this_column(manager, "pipeline_jobs", column, None).await?;
        }
        for column in &mut columns {
            add_column_if_absent(manager, PipelineJobs::Table, column).await?;
        }
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE pipeline_jobs SET attempt = 1 \
                 WHERE attempt = 0 AND status IN \
                   ('pending', 'assigned', 'running', 'manual', 'waiting_approval') \
                   AND (started_at IS NOT NULL OR runner_id IS NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [
            PipelineJobs::LogKeptBytes,
            PipelineJobs::LogKept,
            PipelineJobs::Attempt,
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(PipelineJobs::Table)
                        .drop_column(column)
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
    Attempt,
    LogKept,
    LogKeptBytes,
}

#[cfg(test)]
mod tests {
    use sea_orm::ConnectionTrait;

    use super::*;

    /// F1-R1: a job that was handed out and has not finished is on its first
    /// attempt, in every status it can be in. The finished ones, which can be
    /// millions, are left. A second start changes nothing.
    #[tokio::test]
    async fn only_jobs_that_have_not_finished_are_given_an_attempt() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("open a database");
        db.execute_unprepared(
            "CREATE TABLE pipeline_jobs (id BIGINT PRIMARY KEY, status TEXT NOT NULL, \
               started_at TEXT NULL, runner_id BIGINT NULL); \
             CREATE INDEX idx_pipeline_jobs_status_runner ON pipeline_jobs (status, runner_id); \
             INSERT INTO pipeline_jobs VALUES \
               (1, 'pending', NULL, NULL), (2, 'pending', '2026-12-01', NULL), \
               (3, 'assigned', NULL, 5), (4, 'running', '2026-12-01', NULL), \
               (5, 'manual', '2026-12-01', NULL), (6, 'waiting_approval', '2026-12-01', NULL), \
               (7, 'success', '2026-12-01', 5), (8, 'failed', '2026-12-01', 5), \
               (9, 'canceled', '2026-12-01', NULL), (10, 'skipped', NULL, NULL);",
        )
        .await
        .expect("seed");
        let manager = SchemaManager::new(&db);
        for _ in 0..2 {
            Migration.up(&manager).await.expect("migrate");
            let attempts: Vec<i64> = db
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT attempt FROM pipeline_jobs ORDER BY id",
                ))
                .await
                .expect("read the jobs")
                .iter()
                .map(|row| row.try_get("", "attempt").expect("attempt"))
                .collect();
            assert_eq!(attempts, [0, 1, 1, 1, 1, 1, 0, 0, 0, 0]);
        }
    }
}

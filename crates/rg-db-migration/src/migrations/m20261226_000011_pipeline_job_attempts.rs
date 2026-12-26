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
//! A job that is, or was, with an executor counts as its first attempt.

use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [
            PipelineJobs::Attempt,
            PipelineJobs::LogKept,
            PipelineJobs::LogKeptBytes,
        ] {
            add_column_if_absent(
                manager,
                PipelineJobs::Table,
                ColumnDef::new(column).big_integer().not_null().default(0),
            )
            .await?;
        }
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE pipeline_jobs SET attempt = 1 \
                 WHERE attempt = 0 AND (started_at IS NOT NULL OR runner_id IS NOT NULL)",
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

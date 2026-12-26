//! What a registered runner still has to stop (card_61894acf4908).
//!
//! A canceled job has ended in the database before its runner has heard of it.
//! Until the runner says it has stopped, the next pipeline of the same
//! `concurrency.group` must not begin beside it. A row of `runner_job_stops` is
//! one such job. It goes when the runner reports the end of the job, and counts
//! for nothing after `held_until`: a runner that was killed, or is too old to
//! ask about its job, never reports.
//!
//! `concurrency_key` is a copy of the pipeline's, a digest, so that a runner's
//! poll finds the rows of its group by one index. A row that ran out is not
//! looked for again and goes with its job.

use sea_orm_migration::prelude::*;

use super::resumable::create_index_if_absent;

const GROUP_INDEX: &str = "idx_runner_job_stops_group";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(RunnerJobStops::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(RunnerJobStops::JobId)
                            .big_integer()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(RunnerJobStops::PipelineId)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(RunnerJobStops::RepoId)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(RunnerJobStops::ConcurrencyKey)
                            .string_len(64)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(RunnerJobStops::HeldUntil)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_runner_job_stops_job_id")
                            .from(RunnerJobStops::Table, RunnerJobStops::JobId)
                            .to(PipelineJobs::Table, PipelineJobs::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        create_index_if_absent(
            manager,
            RunnerJobStops::Table,
            GROUP_INDEX,
            Index::create()
                .col(RunnerJobStops::RepoId)
                .col(RunnerJobStops::ConcurrencyKey)
                .col(RunnerJobStops::HeldUntil)
                .to_owned(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(RunnerJobStops::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum RunnerJobStops {
    Table,
    JobId,
    PipelineId,
    RepoId,
    ConcurrencyKey,
    HeldUntil,
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    Id,
}

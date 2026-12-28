//! The places of jobs in the queues of concurrency groups (card_5938062699b0).
//!
//! A pipeline needs no such row: it joins its group as it is created, so its id
//! is its place. A job joins the group of its own `concurrency:` when its stage
//! is reached, which may be long after pipelines with a higher id did.
//! `after_pipeline` is the last pipeline the group had by then, and `place`
//! orders the jobs among themselves; both are given out under the group's lock.
//!
//! A row goes with its job. One whose job has ended counts for nothing and is
//! removed by whoever joins the group next, so a group has as many of them as
//! jobs that run or wait, whatever its history.

use sea_orm_migration::prelude::*;

use super::resumable::{create_index_if_absent, create_table_if_absent};

const GROUP_INDEX: &str = "idx_pipeline_job_turns_group";
const PIPELINE_INDEX: &str = "idx_pipeline_job_turns_pipeline";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_table_if_absent(
            manager,
            &Table::create()
                .table(PipelineJobTurns::Table)
                .col(
                    ColumnDef::new(PipelineJobTurns::JobId)
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(PipelineJobTurns::PipelineId)
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(PipelineJobTurns::RepoId)
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(PipelineJobTurns::ConcurrencyKey)
                        .string_len(64)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(PipelineJobTurns::AfterPipeline)
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(PipelineJobTurns::Place)
                        .big_integer()
                        .not_null(),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_pipeline_job_turns_job_id")
                        .from(PipelineJobTurns::Table, PipelineJobTurns::JobId)
                        .to(PipelineJobs::Table, PipelineJobs::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
        create_index_if_absent(
            manager,
            PipelineJobTurns::Table,
            GROUP_INDEX,
            Index::create()
                .col(PipelineJobTurns::RepoId)
                .col(PipelineJobTurns::ConcurrencyKey)
                .col(PipelineJobTurns::Place)
                .to_owned(),
        )
        .await?;
        create_index_if_absent(
            manager,
            PipelineJobTurns::Table,
            PIPELINE_INDEX,
            Index::create().col(PipelineJobTurns::PipelineId).to_owned(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(PipelineJobTurns::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PipelineJobTurns {
    Table,
    JobId,
    PipelineId,
    RepoId,
    ConcurrencyKey,
    AfterPipeline,
    Place,
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    Id,
}

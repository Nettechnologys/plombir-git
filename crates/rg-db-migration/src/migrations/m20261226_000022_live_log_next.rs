//! Which piece of its live log a job takes next (W18L-R3).
//!
//! The pieces of an attempt are numbered from 0, and -1 says that its live log is
//! over. Every server on the database reads the same number, so a piece is written
//! once and nothing is written after the log the attempt ended with.
//!
//! A job that runs during the upgrade has 0 here and pieces in its log already.
//! The next one has another number, so its live log ends there.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut column = ColumnDef::new(PipelineJobs::LiveLogNext)
            .big_integer()
            .not_null()
            .default(0)
            .to_owned();
        has_this_column(manager, "pipeline_jobs", &column, None).await?;
        add_column_if_absent(manager, PipelineJobs::Table, &mut column).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(PipelineJobs::Table)
                    .drop_column(PipelineJobs::LiveLogNext)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    LiveLogNext,
}

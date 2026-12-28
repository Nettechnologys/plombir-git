//! Whose place a job takes among the others of its pipeline: the id of the
//! placeholder of a matrix that reads what a needed job leaves, on each job it has
//! become. They are written long after the jobs that stand behind them in the file.
//! `NULL` for every other job, and for all there are when this runs: those stand
//! where their id says.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut column = ColumnDef::new(PipelineJobs::InPlaceOf)
            .big_integer()
            .null()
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
                    .drop_column(PipelineJobs::InPlaceOf)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    InPlaceOf,
}

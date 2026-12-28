//! Where a job deployed to (card_1896cfed00da): the `environment.url` of an Actions
//! job, as it came out once the last step had ended. `NULL` for a job without one,
//! which every row is that exists when this runs.
//!
//! The index finds the last address of an environment (`ci_environment_ops`), past any
//! number of jobs that failed since. MySQL has no partial index, so there it holds the
//! jobs without an address as well.

use sea_orm::DatabaseBackend;
use sea_orm_migration::prelude::*;

use super::resumable::{
    add_column_if_absent, create_index_if_absent, has_this_column, has_this_index,
};

const INDEX: &str = "idx_pipeline_jobs_environment_url";

#[derive(DeriveMigrationName)]
pub struct Migration;

fn index(backend: DatabaseBackend) -> IndexCreateStatement {
    let mut index = Index::create();
    index
        .col(PipelineJobs::EnvironmentId)
        .col(PipelineJobs::Status)
        .col(PipelineJobs::FinishedAt);
    if backend != DatabaseBackend::MySql {
        index.and_where(Expr::col(PipelineJobs::EnvironmentUrl).is_not_null());
    }
    index
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let index = index(manager.get_database_backend());
        let mut column = ColumnDef::new(PipelineJobs::EnvironmentUrl)
            .text()
            .null()
            .to_owned();
        // Both are looked for before the first one is made: a refusal leaves the
        // database as it was.
        has_this_column(manager, "pipeline_jobs", &column, None).await?;
        has_this_index(manager, "pipeline_jobs", INDEX, &index).await?;
        add_column_if_absent(manager, PipelineJobs::Table, &mut column).await?;
        create_index_if_absent(manager, PipelineJobs::Table, INDEX, index).await?;
        Ok(())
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
        manager
            .alter_table(
                Table::alter()
                    .table(PipelineJobs::Table)
                    .drop_column(PipelineJobs::EnvironmentUrl)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    EnvironmentId,
    EnvironmentUrl,
    FinishedAt,
    Status,
}

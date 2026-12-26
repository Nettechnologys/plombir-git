use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260510_000003_add_pipeline_jobs_updated_at"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Add updated_at column to pipeline_jobs
        add_column_if_absent(
            manager,
            PipelineJobs::Table,
            ColumnDef::new(PipelineJobs::UpdatedAt).date_time().null(),
        )
        .await?;

        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite does not support DROP COLUMN in ALTER TABLE
        // For production, use a proper migration strategy
        Ok(())
    }
}

#[derive(Iden)]
enum PipelineJobs {
    Table,
    UpdatedAt,
}

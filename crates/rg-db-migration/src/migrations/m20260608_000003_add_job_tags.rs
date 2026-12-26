use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260608_000003_add_job_tags"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column_if_absent(
            manager,
            PipelineJobs::Table,
            ColumnDef::new(PipelineJobs::Tags).string().null(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(PipelineJobs::Table)
                    .drop_column(PipelineJobs::Tags)
                    .to_owned(),
            )
            .await
    }
}

#[derive(Iden)]
enum PipelineJobs {
    Table,
    Tags,
}

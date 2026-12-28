//! How long the logs of CI jobs are kept (card_d2d1294d9d26).
//!
//! `ci_retention_policies.log_retention_days` is what the repository has chosen;
//! without it the `[ci].log_retention_days` of the server holds.
//! `pipeline_jobs.log_removed_at` is when the log of a job was deleted for its age,
//! and `idx_pipeline_jobs_repo_log_end (repo_id, log_removed_at, finished_at, id)`
//! finds the jobs of a repository whose logs are due, in the order they ended.

use sea_orm_migration::prelude::*;

use super::resumable::{
    add_column_if_absent, create_index_if_absent, has_this_column, has_this_index,
};

const INDEX: &str = "idx_pipeline_jobs_repo_log_end";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut days = ColumnDef::new(CiRetentionPolicies::LogRetentionDays)
            .integer()
            .null()
            .to_owned();
        let mut removed_at = ColumnDef::new(PipelineJobs::LogRemovedAt)
            .date_time()
            .null()
            .to_owned();
        let due = Index::create()
            .col(PipelineJobs::RepoId)
            .col(PipelineJobs::LogRemovedAt)
            .col(PipelineJobs::FinishedAt)
            .col(PipelineJobs::Id)
            .to_owned();
        has_this_column(manager, "ci_retention_policies", &days, None).await?;
        has_this_column(manager, "pipeline_jobs", &removed_at, None).await?;
        has_this_index(manager, "pipeline_jobs", INDEX, &due).await?;
        add_column_if_absent(manager, CiRetentionPolicies::Table, &mut days).await?;
        add_column_if_absent(manager, PipelineJobs::Table, &mut removed_at).await?;
        create_index_if_absent(manager, PipelineJobs::Table, INDEX, due).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name(INDEX)
                    .table(PipelineJobs::Table)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(PipelineJobs::Table)
                    .drop_column(PipelineJobs::LogRemovedAt)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(CiRetentionPolicies::Table)
                    .drop_column(CiRetentionPolicies::LogRetentionDays)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum CiRetentionPolicies {
    Table,
    LogRetentionDays,
}

#[derive(DeriveIden)]
enum PipelineJobs {
    Table,
    Id,
    RepoId,
    FinishedAt,
    LogRemovedAt,
}

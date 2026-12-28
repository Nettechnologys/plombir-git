//! Which issues the merge of a pull request closes (card_e89af83e7919).
//!
//! `pull_requests.closing_issues` holds their numbers from the moment the merge
//! is claimed until they are closed. `issues.closed_by_pull_id` is the pull
//! request an issue was closed by, for as long as it stays closed. It has no
//! foreign key, as the milestone of an issue has none: a pull request goes only
//! with its repository, and so do the issues.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut closing = ColumnDef::new(PullRequests::ClosingIssues)
            .text()
            .null()
            .to_owned();
        let mut closed_by = ColumnDef::new(Issues::ClosedByPullId)
            .big_integer()
            .null()
            .to_owned();
        has_this_column(manager, "pull_requests", &closing, None).await?;
        has_this_column(manager, "issues", &closed_by, None).await?;
        add_column_if_absent(manager, PullRequests::Table, &mut closing).await?;
        add_column_if_absent(manager, Issues::Table, &mut closed_by).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Issues::Table)
                    .drop_column(Issues::ClosedByPullId)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(PullRequests::Table)
                    .drop_column(PullRequests::ClosingIssues)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PullRequests {
    Table,
    ClosingIssues,
}

#[derive(DeriveIden)]
enum Issues {
    Table,
    ClosedByPullId,
}

//! `review_cursor` on an agent run: how far into a pull request's review the
//! run was handed (ADR-0001 D11; card_5123a85574c3).
//!
//! A reviewer mentions the bot on its pull request, and the run that starts
//! gets the review comments the bot has not worked on yet. "Not yet" is read
//! from the runs, not from anything a person can click in the UI: a comment
//! is new to the bot when it was written after the newest cursor of the
//! earlier rounds on the pull request that succeeded — a round that failed or
//! was cancelled did not do what it was asked, so its comments stay new.
//!
//! The cursor is the moment the server read the review for the run's task,
//! taken *before* the read, so a comment written while the task was being put
//! together reaches this run or the next one — never neither.
//!
//! `NULL` is a run that read no review: the first run of an issue, and every
//! run recorded before this column. The first iteration on a pull request
//! therefore reads all of its review.

use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261128_000003_agent_run_review_cursor"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_column("agent_runs", "review_cursor").await? {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(AgentRuns::Table)
                    .add_column(
                        ColumnDef::new(AgentRuns::ReviewCursor)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column("agent_runs", "review_cursor").await? {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(AgentRuns::Table)
                    .drop_column(AgentRuns::ReviewCursor)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum AgentRuns {
    Table,
    ReviewCursor,
}

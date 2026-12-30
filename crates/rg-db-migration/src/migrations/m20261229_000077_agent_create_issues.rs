//! Opt-in permission for an agent profile to create issues during a run,
//! its per-run issue ceiling, and the record of issues each run created
//! (card_ea30e1eef818).
//!
//! - `agent_profiles.can_create_issues` (`BOOLEAN NOT NULL DEFAULT false`) — off
//!   by default so existing profiles keep their current behaviour unchanged.
//! - `agent_profiles.max_issues_per_run` (`BIGINT NOT NULL DEFAULT 10`) — per-run
//!   ceiling enforced inside the issue creation transaction under the run lock.
//! - `agent_run_created_issues` — durable link between a run (and attempt) and
//!   each issue it created. `issue_id` uses `ON DELETE SET NULL` so deleting a
//!   created issue never lowers a run's count or drops the fact that the run
//!   created an issue.

use sea_orm_migration::prelude::*;

use super::resumable::{
    add_column_if_absent, create_index_if_absent, create_table_if_absent, has_this_column,
    has_this_index, has_this_table,
};

const RUN_INDEX: &str = "idx_agent_run_created_issues_run";
const ATTEMPT_INDEX: &str = "idx_agent_run_created_issues_attempt";
const ISSUE_INDEX: &str = "idx_agent_run_created_issues_issue";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let profile_columns = [
            ColumnDef::new(AgentProfiles::CanCreateIssues)
                .boolean()
                .not_null()
                .default(false)
                .to_owned(),
            ColumnDef::new(AgentProfiles::MaxIssuesPerRun)
                .big_integer()
                .not_null()
                .default(10)
                .to_owned(),
        ];

        let table = Table::create()
            .table(AgentRunCreatedIssues::Table)
            .col(
                ColumnDef::new(AgentRunCreatedIssues::Id)
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(AgentRunCreatedIssues::RunId)
                    .big_integer()
                    .not_null(),
            )
            .col(
                ColumnDef::new(AgentRunCreatedIssues::AttemptId)
                    .big_integer()
                    .not_null(),
            )
            .col(
                ColumnDef::new(AgentRunCreatedIssues::IssueId)
                    .big_integer()
                    .null(),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_created_issues_run_id")
                    .from(AgentRunCreatedIssues::Table, AgentRunCreatedIssues::RunId)
                    .to(AgentRuns::Table, AgentRuns::Id)
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_created_issues_attempt_id")
                    .from(
                        AgentRunCreatedIssues::Table,
                        AgentRunCreatedIssues::AttemptId,
                    )
                    .to(AgentRunAttempts::Table, AgentRunAttempts::Id)
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_created_issues_issue_id")
                    .from(AgentRunCreatedIssues::Table, AgentRunCreatedIssues::IssueId)
                    .to(Issues::Table, Issues::Id)
                    .on_delete(ForeignKeyAction::SetNull),
            )
            .to_owned();

        let run_index = Index::create()
            .col(AgentRunCreatedIssues::RunId)
            .col(AgentRunCreatedIssues::Id)
            .to_owned();
        let attempt_index = Index::create()
            .col(AgentRunCreatedIssues::AttemptId)
            .to_owned();
        let issue_index = Index::create()
            .col(AgentRunCreatedIssues::IssueId)
            .unique()
            .to_owned();
        let indexes = [
            (RUN_INDEX, run_index),
            (ATTEMPT_INDEX, attempt_index),
            (ISSUE_INDEX, issue_index),
        ];

        // Check every target name before the first DDL statement so a refusal
        // leaves the database untouched even on MySQL.
        for column in &profile_columns {
            has_this_column(manager, "agent_profiles", column, None).await?;
        }
        has_this_table(manager, &table).await?;
        for (name, index) in &indexes {
            has_this_index(manager, "agent_run_created_issues", name, index).await?;
        }

        for mut column in profile_columns {
            add_column_if_absent(manager, AgentProfiles::Table, &mut column).await?;
        }
        create_table_if_absent(manager, &table).await?;
        for (name, index) in indexes {
            create_index_if_absent(manager, AgentRunCreatedIssues::Table, name, index).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(AgentRunCreatedIssues::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        for column in [
            AgentProfiles::MaxIssuesPerRun,
            AgentProfiles::CanCreateIssues,
        ] {
            if !manager
                .has_column(&AgentProfiles::Table.to_string(), &column.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(AgentProfiles::Table)
                        .drop_column(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum AgentProfiles {
    Table,
    CanCreateIssues,
    MaxIssuesPerRun,
}

#[derive(DeriveIden)]
enum AgentRunCreatedIssues {
    Table,
    Id,
    RunId,
    AttemptId,
    IssueId,
}

#[derive(DeriveIden)]
enum AgentRuns {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum AgentRunAttempts {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum Issues {
    Table,
    Id,
}

#[cfg(test)]
#[tokio::test]
async fn create_issues_migration_is_idempotent_and_rollback_resumes() {
    use sea_orm::{ConnectionTrait, Database};
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let manager = SchemaManager::new(&db);
    db.execute_unprepared(
        "CREATE TABLE agent_profiles (id INTEGER PRIMARY KEY); \
         CREATE TABLE agent_runs (id INTEGER PRIMARY KEY); \
         CREATE TABLE agent_run_attempts (id INTEGER PRIMARY KEY); \
         CREATE TABLE issues (id INTEGER PRIMARY KEY);",
    )
    .await
    .unwrap();

    Migration.up(&manager).await.unwrap();
    Migration.up(&manager).await.unwrap();
    assert!(manager
        .has_column("agent_profiles", "can_create_issues")
        .await
        .unwrap());
    assert!(manager
        .has_column("agent_profiles", "max_issues_per_run")
        .await
        .unwrap());
    assert!(manager.has_table("agent_run_created_issues").await.unwrap());

    Migration.down(&manager).await.unwrap();
    Migration.down(&manager).await.unwrap();
    assert!(!manager
        .has_column("agent_profiles", "can_create_issues")
        .await
        .unwrap());
    assert!(!manager
        .has_column("agent_profiles", "max_issues_per_run")
        .await
        .unwrap());
    assert!(!manager.has_table("agent_run_created_issues").await.unwrap());
}

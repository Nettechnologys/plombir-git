//! What the runs of agents ask on their issues (ADR-0002, card_ea30e1eef818).
//!
//! `agent_run_questions` has at most one question of an attempt, and it goes with the
//! attempt: what a lost attempt was about to ask is not what the next one asks.
//! `comment_id` and `posted` are written as the run ends: the comment that shows the
//! question, and the text it was given. A question without them was never asked.
//!
//! On `agent_runs`, `answers_question_id` and `answer_comment_id` say what a run goes
//! on from. They are on the run because a question may start several: one whose run
//! failed may be answered again.

use sea_orm_migration::prelude::*;

use super::resumable::{
    add_column_if_absent, create_index_if_absent, create_table_if_absent, has_this_column,
    has_this_index, has_this_table,
};

const ATTEMPT_INDEX: &str = "idx_agent_run_questions_attempt";
const RUN_INDEX: &str = "idx_agent_run_questions_run";
const COMMENT_INDEX: &str = "idx_agent_run_questions_comment";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let table = Table::create()
            .table(AgentRunQuestions::Table)
            .col(
                ColumnDef::new(AgentRunQuestions::Id)
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(AgentRunQuestions::RunId)
                    .big_integer()
                    .not_null(),
            )
            .col(
                ColumnDef::new(AgentRunQuestions::AttemptId)
                    .big_integer()
                    .not_null(),
            )
            .col(ColumnDef::new(AgentRunQuestions::Body).text().not_null())
            .col(
                ColumnDef::new(AgentRunQuestions::CommentId)
                    .big_integer()
                    .null(),
            )
            .col(ColumnDef::new(AgentRunQuestions::Posted).text().null())
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_questions_run_id")
                    .from(AgentRunQuestions::Table, AgentRunQuestions::RunId)
                    .to(AgentRuns::Table, AgentRuns::Id)
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_questions_attempt_id")
                    .from(AgentRunQuestions::Table, AgentRunQuestions::AttemptId)
                    .to(AgentRunAttempts::Table, AgentRunAttempts::Id)
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_agent_run_questions_comment_id")
                    .from(AgentRunQuestions::Table, AgentRunQuestions::CommentId)
                    .to(IssueComments::Table, IssueComments::Id)
                    .on_delete(ForeignKeyAction::SetNull),
            )
            .to_owned();
        let indexes = [
            (ATTEMPT_INDEX, AgentRunQuestions::AttemptId, true),
            (RUN_INDEX, AgentRunQuestions::RunId, false),
            (COMMENT_INDEX, AgentRunQuestions::CommentId, false),
        ]
        .map(|(name, column, is_unique)| {
            let mut index = Index::create();
            index.col(column);
            if is_unique {
                index.unique();
            }
            (name, index)
        });
        let columns = [AgentRuns::AnswersQuestionId, AgentRuns::AnswerCommentId]
            .map(|column| ColumnDef::new(column).big_integer().null().to_owned());

        // All of them are looked for before the first one is made: a refusal
        // leaves the database as it was.
        has_this_table(manager, &table).await?;
        for (name, index) in &indexes {
            has_this_index(manager, "agent_run_questions", name, index).await?;
        }
        for column in &columns {
            has_this_column(manager, "agent_runs", column, None).await?;
        }

        create_table_if_absent(manager, &table).await?;
        for (name, index) in indexes {
            create_index_if_absent(manager, AgentRunQuestions::Table, name, index).await?;
        }
        for mut column in columns {
            add_column_if_absent(manager, AgentRuns::Table, &mut column).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [AgentRuns::AnswerCommentId, AgentRuns::AnswersQuestionId] {
            if !manager
                .has_column(&AgentRuns::Table.to_string(), &column.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(AgentRuns::Table)
                        .drop_column(column)
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_table(
                Table::drop()
                    .table(AgentRunQuestions::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum AgentRunQuestions {
    Table,
    Id,
    RunId,
    AttemptId,
    Body,
    CommentId,
    Posted,
}

#[derive(DeriveIden)]
enum AgentRuns {
    Table,
    Id,
    AnswersQuestionId,
    AnswerCommentId,
}

#[derive(DeriveIden)]
enum AgentRunAttempts {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum IssueComments {
    Table,
    Id,
}

#[cfg(test)]
#[tokio::test]
async fn a_question_rollback_can_resume_after_the_first_column() {
    use sea_orm::{ConnectionTrait, Database};
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let manager = SchemaManager::new(&db);
    db.execute_unprepared(
        "CREATE TABLE agent_runs(id INTEGER PRIMARY KEY, answers_question_id BIGINT)",
    )
    .await
    .unwrap();
    Migration.down(&manager).await.unwrap();
    assert!(!manager
        .has_column("agent_runs", "answers_question_id")
        .await
        .unwrap());
    Migration.down(&manager).await.unwrap();
}

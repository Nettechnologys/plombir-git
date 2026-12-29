//! Database operations for the questions of agent runs (ADR-0002).

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::agent_run_question::{
    ActiveModel, Column, Entity as QuestionEntity, Model as Question,
};
use crate::entities::issue_comment;

/// Keep `body` as what attempt `attempt_id` of run `run_id` asks, in place of what it
/// asked before. For whoever holds the run ([`super::agent_run_ops::lock_run`]).
pub async fn keep(
    tx: &impl ConnectionTrait,
    run_id: i64,
    attempt_id: i64,
    body: &str,
) -> Result<()> {
    if of_attempt(tx, attempt_id).await?.is_some() {
        QuestionEntity::update_many()
            .col_expr(Column::Body, sea_query::Expr::value(body))
            .filter(Column::AttemptId.eq(attempt_id))
            .exec(tx)
            .await
            .context("db: reword the question of an agent run")?;
        return Ok(());
    }
    ActiveModel {
        run_id: Set(run_id),
        attempt_id: Set(attempt_id),
        body: Set(body.to_string()),
        comment_id: Set(None),
        posted: Set(None),
        ..Default::default()
    }
    .insert(tx)
    .await
    .context("db: keep the question of an agent run")?;
    Ok(())
}

/// Forget what run `run_id` was about to ask.
pub async fn forget_unasked(db: &impl ConnectionTrait, run_id: i64) -> Result<()> {
    QuestionEntity::delete_many()
        .filter(Column::RunId.eq(run_id))
        .filter(Column::Posted.is_null())
        .exec(db)
        .await
        .context("db: forget what an agent run was about to ask")?;
    Ok(())
}

/// What attempt `attempt_id` asks.
pub async fn of_attempt(db: &impl ConnectionTrait, attempt_id: i64) -> Result<Option<Question>> {
    QuestionEntity::find()
        .filter(Column::AttemptId.eq(attempt_id))
        .one(db)
        .await
        .context("db: find the question of an agent run's attempt")
}

/// What run `run_id` has asked.
pub async fn asked_by_run(db: &impl ConnectionTrait, run_id: i64) -> Result<Option<Question>> {
    QuestionEntity::find()
        .filter(Column::RunId.eq(run_id))
        .filter(Column::Posted.is_not_null())
        .one(db)
        .await
        .context("db: find what an agent run asked")
}

/// What each of the runs `run_ids` has asked.
pub async fn asked_by_runs(db: &impl ConnectionTrait, run_ids: &[i64]) -> Result<Vec<Question>> {
    if run_ids.is_empty() {
        return Ok(Vec::new());
    }
    QuestionEntity::find()
        .filter(Column::RunId.is_in(run_ids.iter().copied()))
        .filter(Column::Posted.is_not_null())
        .all(db)
        .await
        .context("db: find what agent runs asked")
}

pub async fn find_by_id(db: &impl ConnectionTrait, id: i64) -> Result<Option<Question>> {
    QuestionEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find the question of an agent run by id")
}

/// `question_id` was asked: `comment` shows it. `false` when it is not there to be asked
/// any more, and then nobody may see `comment` either.
pub async fn shown_as(
    db: &impl ConnectionTrait,
    question_id: i64,
    comment: &issue_comment::Model,
) -> Result<bool> {
    let shown = QuestionEntity::update_many()
        .col_expr(Column::CommentId, sea_query::Expr::value(comment.id))
        .col_expr(
            Column::Posted,
            sea_query::Expr::value(comment.body.as_str()),
        )
        .filter(Column::Id.eq(question_id))
        .filter(Column::Posted.is_null())
        .exec(db)
        .await
        .context("db: point an agent's question at its comment")?;
    Ok(shown.rows_affected == 1)
}

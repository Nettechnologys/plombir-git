//! Issues created by an agent run — maps to `agent_run_created_issues`
//! (card_ea30e1eef818).
//!
//! `issue_id` uses `ON DELETE SET NULL` so deleting a created issue never lowers
//! the per-run issue count or hides the fact that the run created an issue.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_run_created_issues")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub run_id: i64,
    pub attempt_id: i64,
    pub issue_id: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::agent_run::Entity",
        from = "Column::RunId",
        to = "super::agent_run::Column::Id"
    )]
    Run,
    #[sea_orm(
        belongs_to = "super::agent_run_attempt::Entity",
        from = "Column::AttemptId",
        to = "super::agent_run_attempt::Column::Id"
    )]
    Attempt,
    #[sea_orm(
        belongs_to = "super::issue::Entity",
        from = "Column::IssueId",
        to = "super::issue::Column::Id"
    )]
    Issue,
}

impl ActiveModelBehavior for ActiveModel {}

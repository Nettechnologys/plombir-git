//! What an agent run asks on its issue — maps to the `agent_run_questions` table
//! (ADR-0002).
//!
//! Whether the question waits for an answer is not kept here: that depends on the
//! issue, on the comment and on the runs since, and is read from them
//! (`rg_core::agent::question`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_run_questions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub run_id: i64,
    /// The attempt that asks; it asks once. What a lost attempt left is never shown.
    #[sea_orm(unique)]
    pub attempt_id: i64,
    /// The question as the agent worded it.
    #[sea_orm(column_type = "Text")]
    pub body: String,
    /// The comment that shows it. `None` until the run has ended, and again once the
    /// comment is deleted.
    pub comment_id: Option<i64>,
    /// The text that comment was given. One that says anything else was edited.
    #[sea_orm(column_type = "Text", nullable)]
    pub posted: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::agent_run::Entity",
        from = "Column::RunId",
        to = "super::agent_run::Column::Id"
    )]
    Run,
}

impl ActiveModelBehavior for ActiveModel {}

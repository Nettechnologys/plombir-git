//! A push to an agent's branch whose pipeline a person let run — maps to the
//! `withheld_pushes` table (card_6a3d63af7ea7).
//!
//! The row says that the question what to run was answered. It is written with
//! the pipeline, so of two approvals at once only one finds it unanswered.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "withheld_pushes")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub repository_id: i64,
    pub commit_sha: String,
    /// A digest of the full ref name.
    pub ref_key: String,
    /// The pipeline that was started, or the failed one that says why none
    /// could be; `None` when no workflow runs on the push.
    pub pipeline_id: Option<i64>,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::repository::Entity",
        from = "Column::RepositoryId",
        to = "super::repository::Column::Id",
        on_delete = "Cascade"
    )]
    Repository,
}

impl ActiveModelBehavior for ActiveModel {}

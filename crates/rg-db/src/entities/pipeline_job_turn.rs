//! The place of a job in the queue of its own `concurrency.group` — maps to the
//! `pipeline_job_turns` table (card_5938062699b0). See
//! `ops::pipeline_concurrency_ops` for the order.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pipeline_job_turns")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub job_id: i64,
    pub pipeline_id: i64,
    pub repo_id: i64,
    /// [`crate::concurrency_key::concurrency_key`] of the job's group.
    pub concurrency_key: String,
    /// The last pipeline of the group when the job joined it, whether it has
    /// finished or not; `0` for none. The job comes after it, and before every
    /// pipeline with a higher id.
    pub after_pipeline: i64,
    /// The order among the jobs of the group.
    pub place: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::pipeline_job::Entity",
        from = "Column::JobId",
        to = "super::pipeline_job::Column::Id",
        on_delete = "Cascade"
    )]
    Job,
}

impl Related<super::pipeline_job::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Job.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

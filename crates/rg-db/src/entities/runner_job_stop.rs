//! A job the server has ended and a registered runner may still be at work on
//! — maps to the `runner_job_stops` table (card_61894acf4908).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "runner_job_stops")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub job_id: i64,
    pub pipeline_id: i64,
    pub repo_id: i64,
    /// The `concurrency_key` of the pipeline.
    pub concurrency_key: String,
    /// The job holds nothing up once a server has listened then or later, whether
    /// its runner has reported or not: see `heard_at`.
    pub held_until: DateTimeUtc,
    /// When a server last listened to the runners. What is left of the term is
    /// from here to `held_until`; nothing is, for good, once this is not before
    /// that. `None` on a row of an earlier version.
    pub heard_at: Option<DateTimeUtc>,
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

impl ActiveModelBehavior for ActiveModel {}

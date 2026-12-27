//! Repository merge-queue entry.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "merge_queue_entries")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub repo_id: i64,
    pub pr_id: i64,
    pub enqueued_by_id: i64,
    pub strategy: String,
    /// Monotonic identity of this row's current enqueue attempt. The row is
    /// recycled after terminal states, so its primary key alone is not an
    /// ownership token for an asynchronous queue worker.
    pub attempt_number: i64,
    /// queued / running / merged / failed / canceled
    pub status: String,
    /// Why the entry `failed`. In a `running` one, what withdrew the consent to
    /// merge since it was claimed, as JSON: it does not go back to `queued`.
    pub failure_reason: Option<String>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    /// When the merge of a `running` entry began. In a `queued` one, when a merge
    /// of it began that was cut short.
    pub started_at: Option<DateTimeUtc>,
    pub finished_at: Option<DateTimeUtc>,
    pub merge_group_sha: Option<String>,
    pub merge_group_base_sha: Option<String>,
    pub merge_group_head_sha: Option<String>,
    pub merge_group_pipeline_id: Option<i64>,
    /// When processing this entry first failed for a reason that may pass, if it
    /// has done nothing else since. Forgotten with a new head and a new attempt.
    /// In a `running` one, when the merge before this one began, if it was cut
    /// short.
    pub failing_since: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::repository::Entity",
        from = "Column::RepoId",
        to = "super::repository::Column::Id"
    )]
    Repository,
    #[sea_orm(
        belongs_to = "super::pull_request::Entity",
        from = "Column::PrId",
        to = "super::pull_request::Column::Id"
    )]
    PullRequest,
}

impl Related<super::repository::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repository.def()
    }
}

impl Related<super::pull_request::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::PullRequest.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

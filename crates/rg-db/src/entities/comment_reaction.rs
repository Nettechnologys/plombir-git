//! Comment reaction entity — maps to the `comment_reactions` table.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "comment_reactions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// The comment of an issue this is on; `None` when it is on a review comment.
    pub issue_comment_id: Option<i64>,
    /// The review comment this is on; `None` when it is on the comment of an issue.
    pub review_comment_id: Option<i64>,
    pub user_id: i64,
    /// One of the names in `rg_core::reaction`.
    pub content: String,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::issue_comment::Entity",
        from = "Column::IssueCommentId",
        to = "super::issue_comment::Column::Id"
    )]
    IssueComment,
    #[sea_orm(
        belongs_to = "super::review_comment::Entity",
        from = "Column::ReviewCommentId",
        to = "super::review_comment::Column::Id"
    )]
    ReviewComment,
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::UserId",
        to = "super::user::Column::Id"
    )]
    User,
}

impl Related<super::issue_comment::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::IssueComment.def()
    }
}

impl Related<super::review_comment::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ReviewComment.def()
    }
}

impl Related<super::user::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

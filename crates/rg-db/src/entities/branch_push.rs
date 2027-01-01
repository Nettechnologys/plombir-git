//! One branch one push was about to move — maps to the `branch_pushes` table
//! (F24, card_1b189c69b5ec). A push that failed after this left the row and no
//! ref.
//!
//! It answers whose change a pull request is, which its commits cannot: the
//! author and committer in them are what the pusher's configuration says. The
//! accounts carry no foreign key; one that is gone still pushed.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "branch_pushes")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub repository_id: i64,
    /// `refs/heads/…`.
    pub ref_name: String,
    /// The commit the push leaves the branch at.
    pub new_sha: String,
    /// `None` for a push no account made, as with a deploy key.
    pub pusher_id: Option<i64>,
    /// Whose bot the pusher was at that moment, or who had added the deploy key;
    /// `None` for a person, and for a key whose account was gone.
    pub pusher_owner_id: Option<i64>,
    /// The attempt of an agent run whose token pushed, when one did.
    pub agent_run_attempt_id: Option<i64>,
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

impl Related<super::repository::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repository.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

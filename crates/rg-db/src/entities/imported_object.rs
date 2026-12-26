//! Imported object entity — maps to the `imported_objects` table.
//!
//! Which object of another server's repository became which row here (see
//! `m20261226_000007_imported_objects`).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "imported_objects")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// The repository it was imported into.
    pub repo_id: i64,
    /// The server it comes from: platform, scheme, host, port and path.
    pub origin: String,
    /// The id that server gives the repository.
    pub source_repo_id: i64,
    /// `issue`, `pull_request` or `release`.
    pub kind: String,
    /// What the source calls the object: its number, its id or its tag.
    pub source_id: String,
    /// The row it became, in the table `kind` says. `None` before it is written.
    pub local_id: Option<i64>,
    /// Everything the source has on it was written too.
    pub complete: bool,
    /// The branch an import made, or is about to make, for the head of this
    /// pull request, and the commit it is made at.
    pub branch: Option<String>,
    pub branch_sha: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::repository::Entity",
        from = "Column::RepoId",
        to = "super::repository::Column::Id"
    )]
    Repository,
}

impl Related<super::repository::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repository.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

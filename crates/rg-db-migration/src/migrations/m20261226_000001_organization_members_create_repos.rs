//! `members_can_create_repos` on an organization: whether a plain member may
//! create, fork, transfer and import repositories there (card_ae5803b9e525).
//!
//! `FALSE` for every organization, the existing ones included: bringing a
//! repository in is the owners' and admins' decision until an owner hands it
//! to the members.

use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000001_organization_members_create_repos"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column_if_absent(
            manager,
            Organizations::Table,
            ColumnDef::new(Organizations::MembersCanCreateRepos)
                .boolean()
                .not_null()
                .default(false),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Organizations::Table)
                    .drop_column(Organizations::MembersCanCreateRepos)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum Organizations {
    Table,
    MembersCanCreateRepos,
}

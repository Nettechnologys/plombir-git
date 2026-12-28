//! `repository_purges`: repositories whose rows went with their account, and
//! whose issues and pull requests are still being deleted (card_ff84ff3e3a40).
//!
//! `repositories.owner_id` takes the row of a repository along with the account
//! that owned it. `issues.repo_id` and `pull_requests.repo_id` have no foreign
//! key, so what was written there stayed. The transaction that deletes the
//! account names its repositories here, the rows go in portions after it, and
//! the name goes last: whatever stops in between, a later pass goes on.
//!
//! `repo_id` has no foreign key: the row it names is gone by then.
//!
//! What earlier deletions left behind is not touched. That is for the operator
//! to decide, and nothing brings it back.

use sea_orm_migration::prelude::*;

use super::resumable::create_table_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261228_000001_repository_purges"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_table_if_absent(
            manager,
            &Table::create()
                .table(RepositoryPurges::Table)
                .col(
                    ColumnDef::new(RepositoryPurges::RepoId)
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(RepositoryPurges::CreatedAt)
                        .timestamp_with_time_zone()
                        .not_null(),
                )
                .to_owned(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(RepositoryPurges::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum RepositoryPurges {
    Table,
    RepoId,
    CreatedAt,
}

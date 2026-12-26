//! `branch_pushes`: who moved a branch to which commit (F24,
//! card_1b189c69b5ec).
//!
//! A protected branch asks for an approval by somebody other than whoever made
//! the change. Who opened the pull request does not tell — any reader may open
//! one of a branch somebody else pushed — and neither do the commits: the
//! names in them are whatever the committer's configuration says. The server
//! knows who authenticated the push, so it writes that down.
//!
//! - One row per branch a push moves, for the commit it moves it to. It is
//!   written before the branch moves and never changed: a push that cannot be
//!   recorded is refused, and one that fails after it leaves a row for a commit
//!   it did not publish, which says nothing about any other push.
//! - `pusher_id` and `pusher_owner_id` carry no foreign key on purpose, like
//!   `agent_runs.bot_id`. Deleting an account must neither be held up by its
//!   pushes nor turn "somebody who has left pushed this" into "nobody did".
//!   `pusher_id` is `NULL` for a push no account made: a deploy key's.
//! - `pusher_owner_id` is the owner a bot had when it pushed. After the bot is
//!   deleted nothing else says whose it was, and its owner could approve its
//!   change.
//! - `agent_run_attempt_id` is the attempt whose token pushed; the run behind
//!   it names the person who asked for it. No foreign key either: the run goes
//!   with its repository, and so do these rows.
//! - The repository owns its rows (`ON DELETE CASCADE`).
//!
//! `new_sha` has room for a SHA-256 object id and a fixed width, so MySQL can
//! index it without a prefix length. A ref name is free text.

use sea_orm_migration::prelude::*;

use super::resumable::create_index_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000002_branch_pushes"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(BranchPushes::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(BranchPushes::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(BranchPushes::RepositoryId)
                            .big_integer()
                            .not_null(),
                    )
                    .col(ColumnDef::new(BranchPushes::RefName).text().not_null())
                    .col(
                        ColumnDef::new(BranchPushes::NewSha)
                            .string_len(64)
                            .not_null(),
                    )
                    .col(ColumnDef::new(BranchPushes::PusherId).big_integer().null())
                    .col(
                        ColumnDef::new(BranchPushes::PusherOwnerId)
                            .big_integer()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(BranchPushes::AgentRunAttemptId)
                            .big_integer()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(BranchPushes::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_branch_pushes_repository_id")
                            .from(BranchPushes::Table, BranchPushes::RepositoryId)
                            .to(Repositories::Table, Repositories::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        create_index_if_absent(
            manager,
            BranchPushes::Table,
            "idx_branch_pushes_repository_sha",
            Index::create()
                .col(BranchPushes::RepositoryId)
                .col(BranchPushes::NewSha)
                .to_owned(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(BranchPushes::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum BranchPushes {
    Table,
    Id,
    RepositoryId,
    RefName,
    NewSha,
    PusherId,
    PusherOwnerId,
    AgentRunAttemptId,
    CreatedAt,
}

#[derive(DeriveIden)]
enum Repositories {
    Table,
    Id,
}

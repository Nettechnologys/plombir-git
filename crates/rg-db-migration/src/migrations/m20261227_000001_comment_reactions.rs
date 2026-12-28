//! `comment_reactions`: who reacted to a comment, and with what
//! (card_17593f7f902c).
//!
//! - One table for both kinds of comment, as `attachments` is one: exactly one
//!   of `issue_comment_id` and `review_comment_id` is set.
//! - A person has one reaction of a kind on a comment. That is an index for
//!   each of the two columns: rows whose column is `NULL` do not collide on any
//!   of the databases, so neither index sees the other kind of comment.
//! - A reaction says nothing without its comment or without its author, and
//!   goes with either (`ON DELETE CASCADE`). A comment goes the same way with
//!   its issue or its pull request. A deleted repository keeps its issues, its
//!   pull requests and their comments, out of reach of every route, and the
//!   reactions stay with them.
//! - `content` is one of the names in `rg_core::reaction`, ASCII all of them.

use sea_orm_migration::prelude::*;

use super::resumable::{create_index_if_absent, create_table_if_absent};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261227_000001_comment_reactions"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_table_if_absent(
            manager,
            &Table::create()
                .table(CommentReactions::Table)
                .col(
                    ColumnDef::new(CommentReactions::Id)
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(CommentReactions::IssueCommentId)
                        .big_integer()
                        .null(),
                )
                .col(
                    ColumnDef::new(CommentReactions::ReviewCommentId)
                        .big_integer()
                        .null(),
                )
                .col(
                    ColumnDef::new(CommentReactions::UserId)
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(CommentReactions::Content)
                        .string_len(16)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(CommentReactions::CreatedAt)
                        .timestamp_with_time_zone()
                        .not_null(),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_comment_reactions_issue_comment_id")
                        .from(CommentReactions::Table, CommentReactions::IssueCommentId)
                        .to(IssueComments::Table, IssueComments::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_comment_reactions_review_comment_id")
                        .from(CommentReactions::Table, CommentReactions::ReviewCommentId)
                        .to(ReviewComments::Table, ReviewComments::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_comment_reactions_user_id")
                        .from(CommentReactions::Table, CommentReactions::UserId)
                        .to(Users::Table, Users::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
        for (name, comment) in [
            (
                "uq_comment_reactions_issue_comment",
                CommentReactions::IssueCommentId,
            ),
            (
                "uq_comment_reactions_review_comment",
                CommentReactions::ReviewCommentId,
            ),
        ] {
            create_index_if_absent(
                manager,
                CommentReactions::Table,
                name,
                Index::create()
                    .col(comment)
                    .col(CommentReactions::UserId)
                    .col(CommentReactions::Content)
                    .unique()
                    .to_owned(),
            )
            .await?;
        }
        // For the end of an account, which looks for its reactions.
        create_index_if_absent(
            manager,
            CommentReactions::Table,
            "idx_comment_reactions_user_id",
            Index::create().col(CommentReactions::UserId).to_owned(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(CommentReactions::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum CommentReactions {
    Table,
    Id,
    IssueCommentId,
    ReviewCommentId,
    UserId,
    Content,
    CreatedAt,
}

#[derive(DeriveIden)]
enum IssueComments {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum ReviewComments {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum Users {
    Table,
    Id,
}

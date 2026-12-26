//! `commit_named` on a review comment: whoever wrote it said which commit its
//! lines are of (card_f2e454fc3c63).
//!
//! Earlier servers filled `commit_id` with the head of the moment when a client
//! left it out, as their own web page did. The lines had been counted in the
//! diff that page showed, and after a push in between that was another file. The
//! two kinds of row look the same, so a suggestion is applied only where this
//! says that its commit was named.
//!
//! `FALSE` for every row that is there already: which of them were right was not
//! written down and is not guessed.

use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000008_suggestions_name_their_commit"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column_if_absent(
            manager,
            ReviewComments::Table,
            ColumnDef::new(ReviewComments::CommitNamed)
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
                    .table(ReviewComments::Table)
                    .drop_column(ReviewComments::CommitNamed)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ReviewComments {
    Table,
    CommitNamed,
}

//! What an import brought, and from where (card_e0da85bcaa76, card_ec3b6261d072).
//!
//! An import started again has to tell its own work from everything else in the
//! repository. A number and a creation date do not say it: a second source has
//! an issue `#7` too, and a server the history was moved to keeps its dates.
//! `imported_objects` says it, one row per object: which object of which
//! repository on which server became which row here.
//!
//! - `complete` is set in the transaction that writes the object with all that
//!   belongs to it. A row without it is work an import did not finish.
//! - `branch` and `branch_sha` are the branch an import makes for the head of a
//!   pull request from a fork. They are written before the branch is, so a
//!   branch found under such a name belongs to an import only if a row says so.
//! - `local_id` has no foreign key: it is an id of `issues`, `pull_requests` or
//!   `releases`, as `kind` says. A reader checks that the object still exists.
//!
//! `pull_requests.head_is_external` marks a head that was written in a
//! repository of another server. `head_repo_id` cannot: it names a repository
//! here, and `NULL` there means the code is the repository's own.
//!
//! Rows from before this migration have no record, and none is made up for
//! them: their numbers and tags are taken, which an import reports.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::m20261226_000003_identifiers_keep_their_case_mysql::case_sensitive_collation;
use super::resumable::{add_column_if_absent, create_index_if_absent, has_this_column, taken};

const TABLE: &str = "imported_objects";
const SOURCE_INDEX: &str = "uq_imported_objects_source";

#[derive(DeriveMigrationName)]
pub struct Migration;

fn head_is_external() -> ColumnDef {
    ColumnDef::new(PullRequests::HeadIsExternal)
        .boolean()
        .not_null()
        .default(false)
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Asked first: MySQL would keep the table of a migration refused later.
        let marked = has_this_column(manager, "pull_requests", &head_is_external(), None).await?;
        // A path on the source's server and a tag are told apart by their case.
        let collation = match manager.get_database_backend() {
            DatabaseBackend::MySql => {
                Some(case_sensitive_collation(manager.get_connection()).await?)
            }
            _ => None,
        };
        let text = |column: ImportedObjects, length: u32| {
            let mut column = ColumnDef::new(column);
            column.string_len(length);
            if let Some(collation) = collation {
                column.extra(format!("CHARACTER SET utf8mb4 COLLATE {collation}"));
            }
            column
        };
        let columns = [
            ColumnDef::new(ImportedObjects::RepoId)
                .big_integer()
                .not_null()
                .to_owned(),
            text(ImportedObjects::Origin, 255).not_null().to_owned(),
            ColumnDef::new(ImportedObjects::SourceRepoId)
                .big_integer()
                .not_null()
                .to_owned(),
            text(ImportedObjects::Kind, 32).not_null().to_owned(),
            text(ImportedObjects::SourceId, 255).not_null().to_owned(),
            ColumnDef::new(ImportedObjects::LocalId)
                .big_integer()
                .null()
                .to_owned(),
            ColumnDef::new(ImportedObjects::Complete)
                .boolean()
                .not_null()
                .default(false)
                .to_owned(),
            text(ImportedObjects::Branch, 255).null().to_owned(),
            text(ImportedObjects::BranchSha, 64).null().to_owned(),
        ];

        let mut table = Table::create()
            .table(ImportedObjects::Table)
            .col(
                ColumnDef::new(ImportedObjects::Id)
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .foreign_key(
                ForeignKey::create()
                    .from(ImportedObjects::Table, ImportedObjects::RepoId)
                    .to(Repositories::Table, Repositories::Id)
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .to_owned();
        for column in &columns {
            table.col(column.to_owned());
        }
        if !manager.has_table(TABLE).await? {
            manager.create_table(table).await?;
        }
        // The table is this one only if it has these columns.
        for column in &columns {
            let name = column.get_column_name();
            let follows = (name == "repo_id").then_some("repositories");
            if !has_this_column(manager, TABLE, column, follows).await? {
                return Err(taken(
                    &format!("table `{TABLE}`"),
                    &format!("a table without `{name}`"),
                    &format!("a table with `{name}`"),
                ));
            }
        }
        create_index_if_absent(
            manager,
            ImportedObjects::Table,
            SOURCE_INDEX,
            Index::create()
                .unique()
                .col(ImportedObjects::RepoId)
                .col(ImportedObjects::Origin)
                .col(ImportedObjects::SourceRepoId)
                .col(ImportedObjects::Kind)
                .col(ImportedObjects::SourceId)
                .to_owned(),
        )
        .await?;
        if marked {
            return Ok(());
        }
        add_column_if_absent(manager, PullRequests::Table, &mut head_is_external()).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager
            .has_column("pull_requests", "head_is_external")
            .await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(PullRequests::Table)
                        .drop_column(PullRequests::HeadIsExternal)
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_table(
                Table::drop()
                    .table(ImportedObjects::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ImportedObjects {
    Table,
    Id,
    RepoId,
    Origin,
    SourceRepoId,
    Kind,
    SourceId,
    LocalId,
    Complete,
    Branch,
    BranchSha,
}

#[derive(DeriveIden)]
enum Repositories {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum PullRequests {
    Table,
    HeadIsExternal,
}

//! A withheld push starts once, and a concurrency group is found by its key.
//!
//! **`withheld_pushes`** (card_6a3d63af7ea7). A push to an agent's branch waits
//! for a person to approve the commit. Two approvals of it at once each asked
//! whether there was a pipeline yet, and each started one. The row is written in
//! the transaction that publishes the pipeline, and its key is unique, so there
//! is one. It is also written when there is nothing to run: `pipeline_id` is
//! `NULL` then.
//!
//! - `ref_key` is a digest of the ref: a ref is longer than MySQL indexes, and
//!   its default collation takes `Fix` and `fix` for one branch.
//! - `pipeline_id` carries no foreign key. A deleted pipeline has been run, and
//!   approving its commit again does not run it again.
//!
//! **`pipelines.concurrency_key`** (card_e7e839ab9027). The case of a group did
//! not count from one release to the next, so an unfinished pipeline of
//! `Deploy` and a new one of `deploy` did not see each other. Both are found by
//! [`concurrency_key`] from now on, which is written here for the pipelines that
//! are not finished. A finished one never holds a group again and keeps `NULL`.
//!
//! The rows of `pipeline_concurrency_locks` name a group in the old way. They
//! are locked for the length of a transaction and say nothing in between, so
//! they go, and the next pipeline of a group writes its own.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, Statement, Value};

use super::resumable::{
    add_column_if_absent, create_index_if_absent, create_table_if_absent, has_this_column,
    has_this_index,
};
use crate::concurrency_key::concurrency_key;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000013_withheld_pushes_and_concurrency_keys"
    }
}

const KEY_INDEX: &str = "idx_pipelines_repo_concurrency_key";

async fn write_keys(db: &SchemaManagerConnection<'_>) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let unfinished = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT id, concurrency_group FROM pipelines \
             WHERE concurrency_group IS NOT NULL AND concurrency_key IS NULL \
               AND status IN ('pending', 'assigned', 'running', 'manual', 'waiting_approval')",
        ))
        .await?;
    for row in unfinished {
        let id: i64 = row.try_get("", "id")?;
        let group: String = row.try_get("", "concurrency_group")?;
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(
                backend,
                "UPDATE pipelines SET concurrency_key = ? WHERE id = ?",
            ),
            [Value::from(concurrency_key(&group)), Value::from(id)],
        ))
        .await?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut key = ColumnDef::new(Pipelines::ConcurrencyKey)
            .string_len(64)
            .null()
            .to_owned();
        let by_key = Index::create()
            .col(Pipelines::RepoId)
            .col(Pipelines::ConcurrencyKey)
            .to_owned();
        // Asked first: MySQL would keep the table of a migration refused later.
        has_this_column(manager, "pipelines", &key, None).await?;
        has_this_index(manager, "pipelines", KEY_INDEX, &by_key).await?;
        create_table_if_absent(
            manager,
            &Table::create()
                .table(WithheldPushes::Table)
                .col(
                    ColumnDef::new(WithheldPushes::Id)
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(WithheldPushes::RepositoryId)
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WithheldPushes::CommitSha)
                        .string_len(64)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WithheldPushes::RefKey)
                        .string_len(64)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WithheldPushes::PipelineId)
                        .big_integer()
                        .null(),
                )
                .col(
                    ColumnDef::new(WithheldPushes::CreatedAt)
                        .timestamp_with_time_zone()
                        .not_null(),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_withheld_pushes_repository_id")
                        .from(WithheldPushes::Table, WithheldPushes::RepositoryId)
                        .to(Repositories::Table, Repositories::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
        create_index_if_absent(
            manager,
            WithheldPushes::Table,
            "uq_withheld_pushes_repository_commit_ref",
            Index::create()
                .unique()
                .col(WithheldPushes::RepositoryId)
                .col(WithheldPushes::CommitSha)
                .col(WithheldPushes::RefKey)
                .to_owned(),
        )
        .await?;

        add_column_if_absent(manager, Pipelines::Table, &mut key).await?;
        create_index_if_absent(manager, Pipelines::Table, KEY_INDEX, by_key).await?;
        let db = manager.get_connection();
        write_keys(db).await?;
        db.execute_unprepared("DELETE FROM pipeline_concurrency_locks")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index("pipelines", KEY_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(KEY_INDEX)
                        .table(Pipelines::Table)
                        .to_owned(),
                )
                .await?;
        }
        if manager.has_column("pipelines", "concurrency_key").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(Pipelines::Table)
                        .drop_column(Pipelines::ConcurrencyKey)
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_table(
                Table::drop()
                    .table(WithheldPushes::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum WithheldPushes {
    Table,
    Id,
    RepositoryId,
    CommitSha,
    RefKey,
    PipelineId,
    CreatedAt,
}

#[derive(DeriveIden)]
enum Pipelines {
    Table,
    RepoId,
    ConcurrencyKey,
}

#[derive(DeriveIden)]
enum Repositories {
    Table,
    Id,
}

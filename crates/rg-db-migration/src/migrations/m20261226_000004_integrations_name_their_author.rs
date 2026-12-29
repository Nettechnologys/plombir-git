//! `created_by_id` on `webhooks`, `mirrors` and `push_mirrors`: who configured
//! it (card_1a06eda8bb7e).
//!
//! Each of the three carries a repository to or from an address its author
//! chose, and goes on doing so after the author was removed. Without the author
//! nothing could say what somebody leaves behind; `deploy_keys` has had the
//! column from the start.
//!
//! `NULL` for every row that is there already: who made it was not written down
//! and is not guessed. `ON DELETE SET NULL`, as for the rest of a repository's
//! configuration (`m20260805_000004_repo_config_outlives_its_author`).
//!
//! A column and its reference are one statement on every backend, so there is
//! no moment at which a table has the one without the other; which tables
//! already have both is looked up, because MySQL commits each on its own.

use sea_orm::{ConnectionTrait, DatabaseBackend};
use sea_orm_migration::prelude::*;

use super::resumable::{create_index_if_absent, has_column_with, has_this_index};

/// The three tables, each with the name of its index.
const TABLES: [(&str, &str); 3] = [
    ("webhooks", "idx_webhooks_created_by"),
    ("mirrors", "idx_mirrors_created_by"),
    ("push_mirrors", "idx_push_mirrors_created_by"),
];
const COLUMN: &str = "created_by_id";
const AUTHOR: &str = "users(id) ON DELETE SET NULL";

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000004_integrations_name_their_author"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let column = ColumnDef::new(Alias::new(COLUMN))
            .big_integer()
            .null()
            .to_owned();
        let on_column = Index::create().col(Alias::new(COLUMN)).to_owned();
        // Every table is looked at before the first one is changed: a refusal
        // leaves the database as it was.
        for (table, index) in TABLES {
            has_column_with(manager, table, &column, Some(AUTHOR)).await?;
            has_this_index(manager, table, index, &on_column).await?;
        }
        for (table, index) in TABLES {
            if !has_column_with(manager, table, &column, Some(AUTHOR)).await? {
                let add = match manager.get_database_backend() {
                    DatabaseBackend::MySql => format!(
                        "ALTER TABLE {table} ADD COLUMN {COLUMN} BIGINT NULL, \
                         ADD CONSTRAINT fk_{table}_created_by FOREIGN KEY ({COLUMN}) \
                         REFERENCES users (id) ON DELETE SET NULL"
                    ),
                    DatabaseBackend::Postgres | DatabaseBackend::Sqlite => format!(
                        "ALTER TABLE {table} ADD COLUMN {COLUMN} BIGINT NULL \
                         REFERENCES users (id) ON DELETE SET NULL"
                    ),
                    _ => unreachable!("no other database is supported"),
                };
                manager.get_connection().execute_unprepared(&add).await?;
            }
            create_index_if_absent(manager, Alias::new(table), index, on_column.clone()).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        for (table, index) in TABLES {
            if !manager.has_column(table, COLUMN).await? {
                continue;
            }
            match manager.get_database_backend() {
                // The index backs the foreign key, so they go together.
                DatabaseBackend::MySql => {
                    connection
                        .execute_unprepared(&format!(
                            "ALTER TABLE {table} DROP FOREIGN KEY fk_{table}_created_by, \
                             DROP INDEX {index}, DROP COLUMN {COLUMN}"
                        ))
                        .await?;
                }
                DatabaseBackend::Postgres | DatabaseBackend::Sqlite => {
                    connection
                        .execute_unprepared(&format!("DROP INDEX IF EXISTS {index}"))
                        .await?;
                    connection
                        .execute_unprepared(&format!("ALTER TABLE {table} DROP COLUMN {COLUMN}"))
                        .await?;
                }
                _ => unreachable!("no other database is supported"),
            }
        }
        Ok(())
    }
}

//! Indexes for four lookups that read a whole table, or all of one
//! repository's rows, to answer with a few (card_52a7ff1102ac).
//!
//! | Index | Statement |
//! |---|---|
//! | `idx_code_index_snapshots_published_key` | a global code search, page and total (`search::service::code_from`): the repository of every hit, by the key it was indexed under |
//! | `idx_agent_runs_repository_prefix` | `agent_run_ops::write_ref_prefixes` |
//! | `idx_agent_runs_active` | `agent_run_ops::active_runs`, every minute; the unfinished runs of a bot or an issue |
//! | `idx_users_retired` | `user_ops::list_user_retirements` |
//!
//! The first was quadratic in the number of indexed repositories, and `/search`
//! answers anybody. To see that a server uses one, put `EXPLAIN` (`EXPLAIN QUERY
//! PLAN` on SQLite) in front of the statement on a table of a real size: on a
//! small one PostgreSQL and MySQL rightly read the table. On SQLite
//! `query_plan_tests` in `rg-db` holds the plans, and `search::service` the first.
//!
//! Two differ on MySQL:
//!
//! - It has no partial index, so `idx_users_retired` is `(deleted_at, id)` there.
//!   Elsewhere it holds the accounts being deleted and nothing else. The whole
//!   column would mislead SQLite: without statistics it takes `deleted_at IS
//!   NULL`, true of nearly every account, for a condition that finds a few.
//! - `idx_agent_runs_repository_prefix` is not made. MySQL indexes a `TEXT`
//!   column by its first characters only and has to read the rows for the rest,
//!   which is what `idx_agent_runs_one_active` has it do already.

use sea_orm::DatabaseBackend;
use sea_orm_migration::prelude::*;

use super::resumable::{create_index_if_absent, has_this_index};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000014_lookup_indexes"
    }
}

/// Every index of this migration on `backend`: its table, its name and itself.
fn indexes(backend: DatabaseBackend) -> Vec<(&'static str, &'static str, IndexCreateStatement)> {
    let on = |columns: &[&str]| {
        let mut index = Index::create();
        for column in columns {
            index.col(Alias::new(*column));
        }
        index
    };
    let mysql = backend == DatabaseBackend::MySql;
    let mut indexes = vec![
        (
            "code_index_snapshots",
            "idx_code_index_snapshots_published_key",
            on(&["published_key"]),
        ),
        ("agent_runs", "idx_agent_runs_active", on(&["active", "id"])),
        (
            "users",
            "idx_users_retired",
            if mysql {
                on(&["deleted_at", "id"])
            } else {
                on(&["id"])
                    .and_where(Expr::col(Alias::new("deleted_at")).is_not_null())
                    .to_owned()
            },
        ),
    ];
    if !mysql {
        indexes.push((
            "agent_runs",
            "idx_agent_runs_repository_prefix",
            on(&["repository_id", "write_ref_prefix"]),
        ));
    }
    indexes
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // All of them are looked for before the first one is made: a refusal
        // leaves the database as it was.
        for (table, name, index) in indexes(manager.get_database_backend()) {
            has_this_index(manager, table, name, &index).await?;
        }
        for (table, name, index) in indexes(manager.get_database_backend()) {
            create_index_if_absent(manager, Alias::new(table), name, index).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (table, name, _) in indexes(manager.get_database_backend()) {
            if manager.has_index(table, name).await? {
                manager
                    .drop_index(Index::drop().name(name).table(Alias::new(table)).to_owned())
                    .await?;
            }
        }
        Ok(())
    }
}

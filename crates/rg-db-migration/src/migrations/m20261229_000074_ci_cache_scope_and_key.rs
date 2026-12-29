//! Store the scope digest, normalized path-set digest, and literal cache key on
//! `ci_cache_entries` so `actions/cache` `restore-keys` can run an indexed
//! byte-order prefix search (`card_8179ead9099d`).
//!
//! Layout by backend:
//! - **SQLite**: `scope_hash`, `version_hash`, `cache_key` (`TEXT`, default
//!   `BINARY` bytewise collation) with B-tree index
//!   `idx_ci_cache_entries_prefix_lookup(repo_id, scope_hash, version_hash, cache_key)`.
//! - **PostgreSQL**: `scope_hash` (`VARCHAR(64)`), `version_hash` (`VARCHAR(64)`),
//!   `cache_key` (`VARCHAR(512) COLLATE "C"`) so `>= p AND < next_prefix(p)` uses
//!   raw UTF-8 byte order regardless of database locale, with the same B-tree index.
//! - **MySQL / MariaDB**: `scope_hash` and `version_hash` as `CHAR(64) CHARACTER SET ascii`
//!   (64 bytes each in InnoDB, no `BINARY` flag so sqlx 0.8 decodes `Option<String>`),
//!   `cache_key` as `VARCHAR(512)` in the server's case-sensitive UTF-8 collation,
//!   plus a `VIRTUAL` generated `cache_key_exact VARBINARY(2048)` column
//!   (`CAST(cache_key AS BINARY)` — same pattern as `m20261226_000018`), indexed by
//!   `idx_ci_cache_entries_prefix_lookup(repo_id, scope_hash, version_hash, cache_key_exact)`.
//!   Total InnoDB key length is under 2200 bytes, well under the 3072-byte ceiling, and
//!   `VARBINARY` compares raw UTF-8 bytes without `PAD SPACE` quirks or sqlx `BINARY`
//!   decode errors.

use sea_orm::DatabaseBackend;
use sea_orm_migration::prelude::*;

use super::case_sensitive_collation;
use super::resumable::{
    add_column_if_absent, create_index_if_absent, has_this_column, has_this_index, read, taken,
    text,
};

const TABLE: &str = "ci_cache_entries";
const INDEX: &str = "idx_ci_cache_entries_prefix_lookup";
const EXACT_COLUMN: &str = "cache_key_exact";
const EXACT_WANTED: &str = "varbinary(2048) virtual generated as cast(cache_key as binary)";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        let mysql_collation = if backend == DatabaseBackend::MySql {
            Some(case_sensitive_collation(manager.get_connection()).await?)
        } else {
            None
        };

        let mut scope_hash = match backend {
            DatabaseBackend::MySql => ColumnDef::new(CiCacheEntries::ScopeHash)
                .char_len(64)
                .extra("CHARACTER SET ascii")
                .null()
                .to_owned(),
            _ => ColumnDef::new(CiCacheEntries::ScopeHash)
                .string_len(64)
                .null()
                .to_owned(),
        };
        let mut version_hash = match backend {
            DatabaseBackend::MySql => ColumnDef::new(CiCacheEntries::VersionHash)
                .char_len(64)
                .extra("CHARACTER SET ascii")
                .null()
                .to_owned(),
            _ => ColumnDef::new(CiCacheEntries::VersionHash)
                .string_len(64)
                .null()
                .to_owned(),
        };
        let mut cache_key = match backend {
            DatabaseBackend::Postgres => ColumnDef::new(CiCacheEntries::CacheKey)
                .string_len(512)
                .extra("COLLATE \"C\"")
                .null()
                .to_owned(),
            DatabaseBackend::MySql => ColumnDef::new(CiCacheEntries::CacheKey)
                .string_len(512)
                .extra(format!(
                    "CHARACTER SET utf8mb4 COLLATE {}",
                    mysql_collation.as_ref().expect("resolved above")
                ))
                .null()
                .to_owned(),
            DatabaseBackend::Sqlite => ColumnDef::new(CiCacheEntries::CacheKey)
                .string_len(512)
                .null()
                .to_owned(),
            _ => unreachable!("no other database is supported"),
        };

        let index = match backend {
            DatabaseBackend::MySql => Index::create()
                .name(INDEX)
                .table(CiCacheEntries::Table)
                .col(CiCacheEntries::RepoId)
                .col(CiCacheEntries::ScopeHash)
                .col(CiCacheEntries::VersionHash)
                .col(CiCacheEntries::CacheKeyExact)
                .to_owned(),
            _ => Index::create()
                .name(INDEX)
                .table(CiCacheEntries::Table)
                .col(CiCacheEntries::RepoId)
                .col(CiCacheEntries::ScopeHash)
                .col(CiCacheEntries::VersionHash)
                .col(CiCacheEntries::CacheKey)
                .to_owned(),
        };

        // Inspect every object before the first DDL statement so a refusal
        // leaves the database untouched.
        let has_scope_hash = has_this_column(manager, TABLE, &scope_hash, None).await?;
        let has_version_hash = has_this_column(manager, TABLE, &version_hash, None).await?;
        let has_cache_key = has_this_column(manager, TABLE, &cache_key, None).await?;
        if has_cache_key && backend == DatabaseBackend::Postgres {
            verify_postgres_c_collation(manager).await?;
        }
        let has_exact = if backend == DatabaseBackend::MySql {
            check_mysql_exact_column(manager).await?
        } else {
            false
        };
        let indexed = has_this_index(manager, TABLE, INDEX, &index).await?;
        if let Some(collation) = mysql_collation {
            let mut add = Vec::new();
            for (exists, name) in [
                (has_scope_hash, "scope_hash"),
                (has_version_hash, "version_hash"),
            ] {
                if !exists {
                    add.push(format!(
                        "ADD COLUMN {name} CHAR(64) CHARACTER SET ascii NULL"
                    ));
                }
            }
            if !has_cache_key {
                add.push(format!("ADD COLUMN cache_key VARCHAR(512) CHARACTER SET utf8mb4 COLLATE {collation} NULL"));
            }
            if !has_exact {
                add.push(format!("ADD COLUMN {EXACT_COLUMN} VARBINARY(2048) GENERATED ALWAYS AS (CAST(cache_key AS BINARY)) VIRTUAL"));
            }
            if !indexed {
                add.push(format!(
                    "ADD INDEX {INDEX} (repo_id,scope_hash,version_hash,{EXACT_COLUMN})"
                ));
            }
            if !add.is_empty() {
                manager
                    .get_connection()
                    .execute_unprepared(&format!("ALTER TABLE {TABLE} {}", add.join(", ")))
                    .await?;
            }
            return Ok(());
        }
        add_column_if_absent(manager, CiCacheEntries::Table, &mut scope_hash).await?;
        add_column_if_absent(manager, CiCacheEntries::Table, &mut version_hash).await?;
        add_column_if_absent(manager, CiCacheEntries::Table, &mut cache_key).await?;
        create_index_if_absent(manager, CiCacheEntries::Table, INDEX, index).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index(TABLE, INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(INDEX)
                        .table(CiCacheEntries::Table)
                        .to_owned(),
                )
                .await?;
        }
        if manager.get_database_backend() == DatabaseBackend::MySql
            && manager.has_column(TABLE, EXACT_COLUMN).await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(CiCacheEntries::Table)
                        .drop_column(CiCacheEntries::CacheKeyExact)
                        .to_owned(),
                )
                .await?;
        }
        for col in [
            CiCacheEntries::CacheKey,
            CiCacheEntries::VersionHash,
            CiCacheEntries::ScopeHash,
        ] {
            let name = match col {
                CiCacheEntries::CacheKey => "cache_key",
                CiCacheEntries::VersionHash => "version_hash",
                CiCacheEntries::ScopeHash => "scope_hash",
                _ => unreachable!(),
            };
            if manager.has_column(TABLE, name).await? {
                manager
                    .alter_table(
                        Table::alter()
                            .table(CiCacheEntries::Table)
                            .drop_column(col)
                            .to_owned(),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

async fn verify_postgres_c_collation(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let query = format!(
        "SELECT COALESCE(col.collname, '') \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_collation col ON col.oid = a.attcollation \
         WHERE n.nspname = current_schema() AND c.relname = '{TABLE}' \
           AND a.attname = 'cache_key' AND NOT a.attisdropped"
    );
    let found = read(manager, query)
        .await?
        .first()
        .map(|row| text(row, 0))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    if found == "C" {
        return Ok(());
    }
    Err(taken(
        &format!("column `cache_key` of `{TABLE}`"),
        &format!("varchar(512) COLLATE \"{found}\" NULL"),
        "varchar(512) COLLATE \"C\" NULL",
    ))
}

async fn check_mysql_exact_column(manager: &SchemaManager<'_>) -> Result<bool, DbErr> {
    let query = format!(
        "SELECT CONCAT(COLUMN_TYPE, ' ', EXTRA, ' as ', COALESCE(GENERATION_EXPRESSION, '')) \
         FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{TABLE}' \
           AND COLUMN_NAME = '{EXACT_COLUMN}'"
    );
    let Some(row) = read(manager, query).await?.into_iter().next() else {
        return Ok(false);
    };
    let found = text(&row, 0)?
        .unwrap_or_default()
        .to_lowercase()
        .replace('`', "")
        .replace(" as char charset binary)", " as binary)");
    if found == EXACT_WANTED {
        return Ok(true);
    }
    Err(taken(
        &format!("column `{EXACT_COLUMN}` of `{TABLE}`"),
        &found,
        EXACT_WANTED,
    ))
}

#[derive(DeriveIden)]
enum CiCacheEntries {
    Table,
    RepoId,
    ScopeHash,
    VersionHash,
    CacheKey,
    CacheKeyExact,
}

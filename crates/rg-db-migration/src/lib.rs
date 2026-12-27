//! Plombir Git schema history: the migrations, the lock that serialises
//! migrators, and the pure helpers a data migration needs.
//!
//! This crate sits below `rg-db` and never depends on it. Before the split the
//! 145 migrations were three quarters of `rg-db`, so every edit to an op or an
//! entity recompiled them and everything downstream. `rg-db` re-exports what
//! callers use — `rg_db::run_migrations`, `rg_db::migrations`,
//! `rg_db::migration_lock`, `rg_db::package_name_key`,
//! `rg_db::package_version_key`, `rg_db::prepare_sql` — so no caller had to change its path.
//! [`email_address`] is shared the same way: what a migration rewrote and what
//! the lookups expect must be one rule.
//!
//! A migration describes the schema as it was on its date. It therefore never
//! reaches for `rg-db`'s live entities: a data migration that needs typed
//! columns declares the few it reads ([`grant_tables`]).

pub mod concurrency_key;
pub mod email_address;
pub mod grant_tables;
pub mod migration_lock;
pub mod migrations;
mod mysql_preflight;
pub mod package_name_key;
pub mod package_version_key;
#[doc(hidden)]
pub mod serialized_user_grants;

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;
use sea_orm_migration::MigratorTrait;

/// Convert portable `?` bind markers in raw SQL to the backend's syntax.
///
/// SeaORM does not rewrite placeholders in `Statement::from_sql_and_values`:
/// PostgreSQL requires `$1`, `$2`, ... while SQLite and MySQL use `?`. Keep
/// raw SQL readable and portable by passing it through this helper first.
/// Question marks inside quoted strings or identifiers are left untouched.
pub fn prepare_sql(backend: sea_orm::DatabaseBackend, sql: &str) -> String {
    if backend != sea_orm::DatabaseBackend::Postgres {
        return sql.to_string();
    }

    let mut result = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote = None;
    let mut parameter = 1;

    while let Some(ch) = chars.next() {
        if let Some(active_quote) = quote {
            result.push(ch);
            if ch == active_quote {
                if chars.peek() == Some(&active_quote) {
                    result.push(chars.next().unwrap());
                } else {
                    quote = None;
                }
            }
            continue;
        }

        match ch {
            '\'' | '"' | '`' => {
                quote = Some(ch);
                result.push(ch);
            }
            '?' => {
                result.push('$');
                result.push_str(&parameter.to_string());
                parameter += 1;
            }
            _ => result.push(ch),
        }
    }

    result
}

/// The name of every migration this build knows, in the order they run: what
/// `seaql_migrations` holds for a database it can open.
pub fn migration_names() -> Vec<String> {
    migrations::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect()
}

/// Run all pending migrations.
///
/// Every caller is serialised against every other process migrating the same
/// database, so the gate cannot be forgotten by the sixth call site the way it
/// would be if each one took it separately. On file-backed SQLite that
/// exclusion is the file lease the caller already holds (`rg_db`'s
/// `sqlite_process_guard`); on PostgreSQL and MySQL it is a lock inside the
/// database itself ([`migration_lock`]), because `Migrator::up` is not
/// idempotent with respect to a concurrent copy of itself there.
pub async fn run_migrations(db: &DatabaseConnection) -> Result<()> {
    let lock = migration_lock::acquire(db, migration_lock::DEFAULT_WAIT).await?;
    let outcome = run_migrations_locked(db).await;
    // Released explicitly on both paths so the next migrator is not left waiting
    // on a socket that has not been noticed yet.
    lock.release().await;
    outcome
}

/// [`run_migrations`] with the lock already held.
async fn run_migrations_locked(db: &DatabaseConnection) -> Result<()> {
    mysql_preflight::refuse_unfit_server(db).await?;
    tracing::info!("Running database migrations");
    migrations::Migrator::up(db, None)
        .await
        .context("migration failed")?;
    if matches!(db, DatabaseConnection::SqlxSqlitePoolConnection(_)) {
        migrations::refresh_sqlite_pool_after_schema_change(
            db.get_sqlite_connection_pool(),
            "database migrations",
        )
        .await
        .context("failed to refresh SQLite connections after migrations")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::prepare_sql;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    #[test]
    fn postgres_raw_sql_placeholders_are_numbered() {
        assert_eq!(
            prepare_sql(
                DatabaseBackend::Postgres,
                "SELECT '?' AS literal, id FROM t WHERE a = ? AND b = ?"
            ),
            "SELECT '?' AS literal, id FROM t WHERE a = $1 AND b = $2"
        );
        assert_eq!(
            prepare_sql(DatabaseBackend::MySql, "SELECT * FROM t WHERE id = ?"),
            "SELECT * FROM t WHERE id = ?"
        );
    }

    /// card_7dd3866bc73e: MySQL 8 as it comes refused the first trigger, with a
    /// dozen migrations behind it.
    #[tokio::test]
    #[ignore = "requires PLOMBIR_GIT_TEST_STOCK_DATABASE_URL: an empty database on a MySQL or MariaDB with a binary log, for a user without SUPER"]
    async fn a_server_that_allows_no_triggers_is_refused_before_the_first_migration() {
        let url = std::env::var("PLOMBIR_GIT_TEST_STOCK_DATABASE_URL")
            .expect("PLOMBIR_GIT_TEST_STOCK_DATABASE_URL must be set");
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .expect("open the test database");
        let refused = crate::run_migrations(&db)
            .await
            .expect_err("a server as it comes allows no triggers");
        let refused = format!("{refused:#}");
        assert!(
            refused.contains("log_bin_trust_function_creators = 1"),
            "{refused}"
        );
        assert!(!refused.contains("1419"), "{refused}");
        let left = db
            .query_all(Statement::from_string(
                DatabaseBackend::MySql,
                "SELECT TABLE_NAME FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE()",
            ))
            .await
            .expect("list the tables");
        assert!(left.is_empty(), "{} tables were left", left.len());
    }
}

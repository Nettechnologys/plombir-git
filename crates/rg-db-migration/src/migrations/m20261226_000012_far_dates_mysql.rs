//! Dates that lie far ahead did not fit their columns on MySQL
//! (card_92825dac99b1).
//!
//! sea-query's `timestamp_with_time_zone()` is `TIMESTAMP` on MySQL, which holds
//! 1970 to January 2038. A token that expires in 2040 and a milestone due then
//! were refused by the insert, and from 2028 on so would be an artifact or a
//! cache entry kept for the ten years a repository may ask for. PostgreSQL and
//! SQLite keep any of them.
//!
//! `DATETIME` holds the years 1000 to 9999 and no time zone. The entities read
//! both as UTC, and `MODIFY` converts by the session's time zone, so it is set
//! to UTC on the connection that converts. With microseconds, as PostgreSQL
//! keeps them: the last second of 9999 would otherwise round up out of range.

use sea_orm::{sqlx, DatabaseBackend};
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() != DatabaseBackend::MySql {
            return Ok(());
        }
        let SchemaManagerConnection::Connection(db) = manager.get_connection() else {
            return Err(DbErr::Custom(
                "far dates: the conversion needs a MySQL connection of its own".to_owned(),
            ));
        };
        let failed = |error: sqlx::Error| DbErr::Custom(format!("far dates: {error}"));
        let mut connection = db
            .get_mysql_connection_pool()
            .acquire()
            .await
            .map_err(failed)?;
        // Its time zone is not the one the pool gave it.
        connection.close_on_drop();
        for statement in [
            "SET time_zone = '+00:00'",
            "ALTER TABLE `access_tokens` MODIFY COLUMN `expires_at` DATETIME(6) NULL",
            "ALTER TABLE `milestones` MODIFY COLUMN `due_date` DATETIME(6) NULL",
            "ALTER TABLE `artifacts` MODIFY COLUMN `expires_at` DATETIME(6) NULL",
            "ALTER TABLE `ci_cache_entries` MODIFY COLUMN `expires_at` DATETIME(6) NOT NULL",
        ] {
            sqlx::query(statement)
                .execute(&mut *connection)
                .await
                .map_err(failed)?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Going back would refuse, or lose, the dates accepted since.
        Ok(())
    }
}

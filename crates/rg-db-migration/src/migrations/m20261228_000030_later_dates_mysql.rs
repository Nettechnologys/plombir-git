//! The dates `m20261226_000012` left behind that lie more than a day ahead
//! (card_13acfa985d25).
//!
//! The next turn of a mirror is up to a year away and a browser is known for half
//! a year, so on MySQL, whose `TIMESTAMP` ends in January 2038, both would have
//! been refused from 2037 on. What that migration says of `DATETIME`, and of the
//! time zone of the connection, holds here too.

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
                "later dates: the conversion needs a MySQL connection of its own".to_owned(),
            ));
        };
        let failed = |error: sqlx::Error| DbErr::Custom(format!("later dates: {error}"));
        let mut connection = db
            .get_mysql_connection_pool()
            .acquire()
            .await
            .map_err(failed)?;
        // Its time zone is not the one the pool gave it.
        connection.close_on_drop();
        for statement in [
            "SET time_zone = '+00:00'",
            "ALTER TABLE `mirrors` MODIFY COLUMN `next_sync_at` DATETIME(6) NULL",
            "ALTER TABLE `push_mirrors` MODIFY COLUMN `next_sync_at` DATETIME(6) NULL",
            "ALTER TABLE `known_browsers` MODIFY COLUMN `expires_at` DATETIME(6) NOT NULL",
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

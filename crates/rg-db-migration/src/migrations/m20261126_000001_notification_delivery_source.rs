//! Migration: the account whose action caused a delivery, on
//! `notification_deliveries`, so the enqueue bounds can be kept per source.
//!
//! The bounds counted one recipient's rows of an event together, whoever
//! caused them. An owner of any organization could add and remove an account
//! in a loop, keep that account's budget full, and so make a genuine notice
//! from another organization be dropped.
//!
//! Rows already in the table keep `NULL`, the source of actions with no
//! signed-in actor; they leave the bounds within 24 hours.
//!
//! Every step checks before it acts, so an interrupted MySQL run, which commits
//! DDL implicitly, completes on the next `up`.
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLE: &str = "notification_deliveries";
const COLUMN: &str = "source_actor_id";

fn alias(value: &str) -> Alias {
    Alias::new(value)
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column(TABLE, COLUMN).await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(alias(TABLE))
                        .add_column(ColumnDef::new(alias(COLUMN)).big_integer().null())
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_column(TABLE, COLUMN).await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(alias(TABLE))
                        .drop_column(alias(COLUMN))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

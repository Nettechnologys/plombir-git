//! How many passes of a mirror in a row ran into a time limit
//! (card_bbd1165047c1).
//!
//! Each of them kept one of the few places passes have for all that time, so
//! the more there were, the longer the mirror waits for the next one.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLES: [&str; 2] = ["mirrors", "push_mirrors"];

/// Adding it to a table takes the definition apart, so each has one of its own.
fn column() -> ColumnDef {
    ColumnDef::new(Mirror::TimedOutPasses)
        .integer()
        .not_null()
        .default(0)
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in TABLES {
            has_this_column(manager, table, &column(), None).await?;
        }
        for table in TABLES {
            add_column_if_absent(manager, Alias::new(table), &mut column()).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in TABLES {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .drop_column(Mirror::TimedOutPasses)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum Mirror {
    TimedOutPasses,
}

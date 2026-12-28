//! When a server last listened to the runners while a stopped job held up its
//! concurrency group (card_77dbcc2f4a5c).
//!
//! A runner that could reach no server has not been silent, so that time is no
//! part of what `held_until` gives it. A row from before this has no time here
//! until a server listens next, and its term is what the clock says.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut column = ColumnDef::new(RunnerJobStops::HeardAt)
            .timestamp_with_time_zone()
            .null()
            .to_owned();
        has_this_column(manager, "runner_job_stops", &column, None).await?;
        add_column_if_absent(manager, RunnerJobStops::Table, &mut column).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(RunnerJobStops::Table)
                    .drop_column(RunnerJobStops::HeardAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum RunnerJobStops {
    Table,
    HeardAt,
}

//! `failing_since` on a merge-queue entry: when the queue first failed to
//! process it, with nothing but failures since (card_8b3d6710eaa7).
//!
//! An error the queue cannot put into words may be over in a minute, so such an
//! entry is passed over and tried again, and given up only once this is an hour
//! ago. A time and not a count: pushes, pipelines and reviews all run the queue,
//! and a short fault would use up any number of attempts.

use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261226_000009_merge_queue_failing_since"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column_if_absent(
            manager,
            MergeQueueEntries::Table,
            ColumnDef::new(MergeQueueEntries::FailingSince)
                .timestamp_with_time_zone()
                .null(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(MergeQueueEntries::Table)
                    .drop_column(MergeQueueEntries::FailingSince)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum MergeQueueEntries {
    Table,
    FailingSince,
}

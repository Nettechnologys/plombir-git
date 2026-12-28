//! Whom the webhooks of a pipeline name as their sender (card_788b6825b9c5).
//!
//! Mostly the account in `triggered_by`. A merge the server makes is the exception:
//! it is somebody's who had asked for it, while the pipeline is started for whoever, if
//! anybody, set the server going, and gets its workload identity in that name.
//!
//! A pipeline that has yet to end gets the sender it would have had. Of one that has
//! ended nobody is told again.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut column = ColumnDef::new(Pipelines::SenderId)
            .big_integer()
            .null()
            .to_owned();
        has_this_column(manager, "pipelines", &column, None).await?;
        add_column_if_absent(manager, Pipelines::Table, &mut column).await?;
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE pipelines SET sender_id = triggered_by \
                 WHERE finished_at IS NULL AND triggered_by IS NOT NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Pipelines::Table)
                    .drop_column(Pipelines::SenderId)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum Pipelines {
    Table,
    SenderId,
}

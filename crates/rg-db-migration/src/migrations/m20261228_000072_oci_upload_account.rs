//! Whose an image layer is that is still arriving, so that there is a limit to how much
//! of them one account has. No foreign key: a row that went with its account would leave
//! its file behind with nothing that names it. `NULL` for the uploads there are when this
//! runs, which are over in a day.

use sea_orm_migration::prelude::*;

use super::resumable::{add_column_if_absent, has_this_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut column = ColumnDef::new(OciUpload::AccountId)
            .big_integer()
            .null()
            .to_owned();
        has_this_column(manager, "oci_upload", &column, None).await?;
        add_column_if_absent(manager, OciUpload::Table, &mut column).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(OciUpload::Table)
                    .drop_column(OciUpload::AccountId)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum OciUpload {
    Table,
    AccountId,
}

//! Whose an image layer is that is still arriving, so that there is a limit to how much
//! of them one account has. No foreign key: a row that went with its account would leave
//! its file behind with nothing that names it. `NULL` for the uploads there are when this
//! runs, which are over in a day.

use sea_orm_migration::prelude::*;

use super::resumable::{
    add_column_if_absent, create_index_if_absent, has_this_column, has_this_index,
};

const INDEX: &str = "idx_oci_upload_account_id";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let index = Index::create()
            .name(INDEX)
            .table(OciUpload::Table)
            .col(OciUpload::AccountId)
            .to_owned();
        let mut column = ColumnDef::new(OciUpload::AccountId)
            .big_integer()
            .null()
            .to_owned();
        // Both are looked for before the first one is made: a refusal leaves the
        // database as it was.
        has_this_column(manager, "oci_upload", &column, None).await?;
        has_this_index(manager, "oci_upload", INDEX, &index).await?;
        add_column_if_absent(manager, OciUpload::Table, &mut column).await?;
        create_index_if_absent(manager, OciUpload::Table, INDEX, index).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index("oci_upload", INDEX).await? {
            manager
                .drop_index(Index::drop().name(INDEX).table(OciUpload::Table).to_owned())
                .await?;
        }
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

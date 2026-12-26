//! Add compression fields to lfs_objects table (2026-04-27)
//!
//! This migration adds compression support for LFS objects:
//! - `compression`: Algorithm used (e.g., "zstd"), NULL = uncompressed
//! - `compressed_size`: Size after compression (NULL for uncompressed)

use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260427_000001_add_lfs_compression"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Add compression column (separate ALTER TABLE for SQLite)
        add_column_if_absent(
            manager,
            LfsObjects::Table,
            ColumnDef::new(Alias::new("compression")).string().null(),
        )
        .await?;

        // Add compressed_size column (separate ALTER TABLE for SQLite)
        add_column_if_absent(
            manager,
            LfsObjects::Table,
            ColumnDef::new(Alias::new("compressed_size"))
                .big_integer()
                .null(),
        )
        .await?;

        tracing::info!("Added compression fields to lfs_objects table");
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Drop compressed_size column first (separate ALTER TABLE for SQLite)
        manager
            .alter_table(
                Table::alter()
                    .table(LfsObjects::Table)
                    .drop_column(Alias::new("compressed_size"))
                    .to_owned(),
            )
            .await?;

        // Drop compression column
        manager
            .alter_table(
                Table::alter()
                    .table(LfsObjects::Table)
                    .drop_column(Alias::new("compression"))
                    .to_owned(),
            )
            .await?;

        tracing::info!("Dropped compression fields from lfs_objects table");
        Ok(())
    }
}

#[derive(Iden)]
pub enum LfsObjects {
    Table,
}

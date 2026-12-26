//! Migration: alter users table for LDAP/SSO/2FA support.
use sea_orm_migration::prelude::*;

use super::resumable::add_column_if_absent;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite supports ADD COLUMN one at a time.
        // auth_provider: "local" | "ldap" | "oauth2"
        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::AuthProvider)
                .string_len(20)
                .not_null()
                .default("local"),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::LdapDn).string_len(512).null(),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::LdapUid).string_len(255).null(),
        )
        .await?;

        // totp_secret is encrypted with AES-GCM before storage
        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::TotpSecret).string_len(128).null(),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::MfaEnabled)
                .boolean()
                .not_null()
                .default(false),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::MfaType).string_len(20).null(),
        )
        .await?;

        // backup codes: JSON array of hashed codes, stored as TEXT
        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::BackupCodes).text().null(),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::LastLoginAt)
                .timestamp_with_time_zone()
                .null(),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::LoginAttempts)
                .integer()
                .not_null()
                .default(0),
        )
        .await?;

        add_column_if_absent(
            manager,
            Users::Table,
            ColumnDef::new(UsersCol::LockedUntil)
                .timestamp_with_time_zone()
                .null(),
        )
        .await?;

        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite does not support DROP COLUMN without recreating the table.
        Ok(())
    }
}

#[derive(Iden)]
enum Users {
    Table,
}

#[derive(Iden)]
enum UsersCol {
    AuthProvider,
    LdapDn,
    LdapUid,
    TotpSecret,
    MfaEnabled,
    MfaType,
    BackupCodes,
    LastLoginAt,
    LoginAttempts,
    LockedUntil,
}

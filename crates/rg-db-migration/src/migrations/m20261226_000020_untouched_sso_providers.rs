//! A public provider nobody has set up creates no accounts
//! (card_5b58b82bcb34).
//!
//! `m20260803_000001` gave every provider of the time `auto_provision = true`,
//! so that a directory in use went on creating accounts. GitHub, Google and
//! GitLab stand in every database, switched off and without keys, and got the
//! same answer: an administrator who filled one in and switched it on had
//! opened the instance to everybody with an account there.
//!
//! Only a provider that is still as it was born is changed: switched off, and
//! without a client. One that somebody has set up keeps what it says, whether
//! it is on or not. Running it again changes nothing.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let absent = |column: SsoProviders| {
            Cond::any()
                .add(Expr::col(column).is_null())
                .add(Expr::col(column).eq(""))
        };
        manager
            .exec_stmt(
                Query::update()
                    .table(SsoProviders::Table)
                    .value(SsoProviders::AutoProvision, false)
                    .and_where(Expr::col(SsoProviders::Slug).is_in(["github", "google", "gitlab"]))
                    .and_where(Expr::col(SsoProviders::Enabled).eq(false))
                    .cond_where(absent(SsoProviders::ClientId))
                    .cond_where(absent(SsoProviders::ClientSecretEnc))
                    .to_owned(),
            )
            .await
    }

    /// Which rows held the other answer is not kept, and an older server reads
    /// both.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

#[derive(DeriveIden, Clone, Copy)]
enum SsoProviders {
    Table,
    Slug,
    Enabled,
    AutoProvision,
    ClientId,
    ClientSecretEnc,
}

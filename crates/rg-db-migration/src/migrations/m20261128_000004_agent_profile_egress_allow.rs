//! `egress_allow` on an agent profile: the hosts a bot's runs may reach on top
//! of the instance's own list (ADR-0001 D8; card_497ae4d54439).
//!
//! An agent run's job has no route out of its container but the egress proxy,
//! and the proxy connects only to the hosts on the run's allowlist: the
//! instance, the model API of the bot's preset, the package registries — and
//! whatever the bot's owner adds here, one entry per line (`host`,
//! `host:port` or `*.domain`).
//!
//! `NULL` adds nothing, which is every profile saved before this column.

use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261128_000004_agent_profile_egress_allow"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_column("agent_profiles", "egress_allow").await? {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(AgentProfiles::Table)
                    .add_column(ColumnDef::new(AgentProfiles::EgressAllow).text().null())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column("agent_profiles", "egress_allow").await? {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(AgentProfiles::Table)
                    .drop_column(AgentProfiles::EgressAllow)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum AgentProfiles {
    Table,
    EgressAllow,
}

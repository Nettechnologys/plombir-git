//! Pending mandatory warnings outlive a completed account deletion.
use sea_orm_migration::prelude::*;

use super::resumable::{create_index_if_absent, create_table_if_absent};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLE: &str = "retired_notification_warnings";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut table = Table::create();
        table
            .table(Alias::new(TABLE))
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(Alias::new("channel"))
                    .string_len(16)
                    .not_null(),
            )
            .col(ColumnDef::new(Alias::new("changed")).text().not_null())
            .col(
                ColumnDef::new(Alias::new("destination_encrypted"))
                    .text()
                    .not_null(),
            )
            .col(ColumnDef::new(Alias::new("token_encrypted")).text().null())
            .col(
                ColumnDef::new(Alias::new("locale"))
                    .string_len(8)
                    .not_null(),
            )
            .col(ColumnDef::new(Alias::new("attempts")).integer().not_null())
            .col(
                ColumnDef::new(Alias::new("lease_token"))
                    .string_len(36)
                    .null(),
            );
        for field in ["created_at", "expires_at", "next_attempt_at"] {
            table.col(
                ColumnDef::new(Alias::new(field))
                    .timestamp_with_time_zone()
                    .not_null(),
            );
        }
        create_table_if_absent(manager, &table).await?;
        for (index, column) in [
            ("idx_retired_warning_due", "next_attempt_at"),
            ("idx_retired_warning_expiry", "expires_at"),
        ] {
            create_index_if_absent(
                manager,
                Alias::new(TABLE),
                index,
                Index::create().col(Alias::new(column)).to_owned(),
            )
            .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(TABLE))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rg_db::{
        entities::notification_delivery,
        notification::Event,
        ops::{notification_delivery_ops as queue, user_ops},
    };
    use sea_orm_migration::sea_orm::EntityTrait;

    #[tokio::test]
    async fn upgrade_preserves_existing_queued_warnings() {
        let url = std::env::var("PLOMBIR_GIT_TEST_NOTIFICATION_UPGRADE_URL")
            .unwrap_or_else(|_| "sqlite::memory:".into());
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        let before = crate::migrations::Migrator::migrations()
            .iter()
            .position(|m| m.name() == Migration.name())
            .unwrap();
        let applied = crate::migrations::Migrator::get_applied_migrations(&db)
            .await
            .unwrap()
            .len();
        let remaining = before
            .checked_sub(applied)
            .expect("upgrade fixture already migrated");
        if remaining > 0 {
            crate::migrations::Migrator::up(&db, Some(remaining.try_into().unwrap()))
                .await
                .unwrap();
        }
        let manager = SchemaManager::new(&db);
        assert!(!manager.has_table(TABLE).await.unwrap());
        let user = user_ops::create_user(
            &db,
            "upgrade-warning",
            "upgrade@example.invalid",
            "fixture",
            "Upgrade",
        )
        .await
        .unwrap();
        let note = queue::QueueEvent::security(user.id, Event::NotificationSettingsChanged, None);
        let mut row = queue::row(
            &note,
            &user,
            &queue::profile(&db, user.id).await.unwrap(),
            "email",
        )
        .unwrap();
        row.previous_destination_encrypted = sea_orm::Set(Some("opaque-upgrade-fixture".into()));
        queue::insert(&db, row).await.unwrap();
        let original = queue::event_rows(&db, user.id, &note.id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        crate::migrations::Migrator::up(&db, Some(1)).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert!(manager.has_table(TABLE).await.unwrap());
        assert_eq!(
            notification_delivery::Entity::find_by_id(original.id)
                .one(&db)
                .await
                .unwrap(),
            Some(original.clone())
        );
        user_ops::delete_by_id(&db, user.id).await.unwrap();
        let retained =
            rg_db::entities::retired_notification_warning::Entity::find_by_id(original.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            Some(retained.destination_encrypted),
            original.previous_destination_encrypted
        );
        assert_eq!(retained.expires_at, original.expires_at);
    }
}

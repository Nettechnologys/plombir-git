//! Applying migrations on SQLite so that a killed process can start again.
//!
//! `sea-orm-migration` wraps a run in a transaction on PostgreSQL only. On
//! SQLite every statement of a migration used to commit on its own and the row
//! in `seaql_migrations` came after the last of them, so a process that died in
//! between — `kill -9`, an OOM kill, a `docker stop` that ran out of patience —
//! left a schema the ledger did not know about, and the next start failed on
//! `index … already exists` until somebody repaired it by hand.
//!
//! SQLite's DDL is transactional, so nothing stops the migration and its ledger
//! row from being one commit. That is the invariant here: **at every commit the
//! file holds, the ledger lists exactly the migrations whose changes are in
//! it.** A crash can only land between two commits, so it can only land on a
//! database the next start knows how to continue.
//!
//! # The rebuilds
//!
//! Seven migrations replace whole tables, which needs `PRAGMA foreign_keys` and
//! `PRAGMA legacy_alter_table` changed first — both are ignored inside a
//! transaction. They already do their work in one transaction of their own, on
//! a pinned connection, so instead of wrapping them the runner names the
//! migration it is applying and the rebuild writes the ledger row itself, just
//! before its `COMMIT` ([`record_in_rebuild`]). Anything such a migration does
//! *outside* that transaction has to be safe to repeat.
//!
//! A migration missing from [`REBUILDS`] fails on every fresh database rather
//! than losing the property quietly: the rebuild refuses a transaction.

use std::collections::HashSet;
use std::time::SystemTime;

use sea_orm::sqlx::SqliteConnection;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use sea_orm_migration::prelude::*;

/// The migrations that rebuild tables in a transaction of their own on SQLite.
pub(super) const REBUILDS: &[&str] = &[
    "m20260730_000001_repositories_namespace_unique",
    "m20260805_000002_uploads_outlive_their_uploader",
    "m20260805_000004_repo_config_outlives_its_author",
    "m20260805_000005_account_owned_rows_follow_their_parent",
    "m20261007_000003_issue_comments_reference_their_issue",
    "m20261014_000002_ci_secret_environments",
    "m20261127_000003_reviews_reference_their_pull_request",
];

const RECORD: &str = "INSERT INTO seaql_migrations (version, applied_at) VALUES (?, ?)";

tokio::task_local! {
    /// The migration whose ledger row the running rebuild has to write.
    static APPLYING: String;
}

/// Apply up to `steps` pending migrations, each in one commit with its row.
pub(super) async fn up<M>(db: &DatabaseConnection, steps: Option<u32>) -> Result<(), DbErr>
where
    M: MigratorTrait,
{
    let pending: HashSet<String> = M::get_pending_migrations(db)
        .await?
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    if pending.is_empty() {
        tracing::info!("No pending migrations");
        return Ok(());
    }

    let limit = steps.map_or(usize::MAX, |steps| {
        usize::try_from(steps).unwrap_or(usize::MAX)
    });
    let mut migrations = M::migrations();
    migrations.retain(|migration| pending.contains(migration.name()));
    migrations.truncate(limit);
    for migration in migrations {
        let name = migration.name();
        tracing::info!("Applying migration '{name}'");
        if REBUILDS.contains(&name) {
            apply_rebuild(db, migration.as_ref()).await?;
        } else {
            apply_in_transaction(db, migration.as_ref()).await?;
        }
        tracing::info!("Migration '{name}' has been applied");
    }
    Ok(())
}

async fn apply_in_transaction(
    db: &DatabaseConnection,
    migration: &dyn MigrationTrait,
) -> Result<(), DbErr> {
    let transaction = db.begin().await?;
    let applied = async {
        // The row goes first: it makes this a write transaction before the
        // migration reads anything, so another writer is waited for here
        // instead of failing the first write after a read.
        record(&transaction, migration.name()).await?;
        migration.up(&SchemaManager::new(&transaction)).await
    }
    .await;
    match applied {
        Ok(()) => transaction.commit().await,
        Err(error) => match transaction.rollback().await {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(DbErr::Migration(format!(
                "{}: {error}; rolling it back also failed: {rollback_error}",
                migration.name()
            ))),
        },
    }
}

async fn apply_rebuild(
    db: &DatabaseConnection,
    migration: &dyn MigrationTrait,
) -> Result<(), DbErr> {
    let name = migration.name();
    APPLYING
        .scope(name.to_owned(), migration.up(&SchemaManager::new(db)))
        .await?;
    // A rebuild with nothing left to do opens no transaction to record itself in.
    if !is_recorded(db, name).await? {
        record(db, name).await?;
    }
    Ok(())
}

/// Write the ledger row of the migration being applied, inside the rebuild's
/// own transaction. Does nothing when the rebuild was not started by [`up`] —
/// a rollback, or a test driving the rebuild directly.
pub(super) async fn record_in_rebuild(
    connection: &mut SqliteConnection,
) -> Result<(), sea_orm::sqlx::Error> {
    let Ok(version) = APPLYING.try_with(Clone::clone) else {
        return Ok(());
    };
    sea_orm::sqlx::query(RECORD)
        .bind(version)
        .bind(unix_seconds())
        .execute(connection)
        .await?;
    Ok(())
}

async fn record<C: ConnectionTrait>(db: &C, version: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        RECORD,
        [version.into(), unix_seconds().into()],
    ))
    .await?;
    Ok(())
}

async fn is_recorded(db: &DatabaseConnection, version: &str) -> Result<bool, DbErr> {
    Ok(db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM seaql_migrations WHERE version = ?",
            [version.into()],
        ))
        .await?
        .is_some())
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            <i64 as TryFrom<u64>>::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a table and then fails, unless the table `repaired` exists.
    struct FailsHalfway;

    impl MigrationName for FailsHalfway {
        fn name(&self) -> &str {
            "m20990101_000001_fails_halfway"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for FailsHalfway {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            db.execute_unprepared("CREATE TABLE half (id INTEGER)")
                .await?;
            if manager.has_table("repaired").await? {
                Ok(())
            } else {
                Err(DbErr::Migration("stopped halfway".to_owned()))
            }
        }
    }

    struct OneMigration;

    #[async_trait::async_trait]
    impl MigratorTrait for OneMigration {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(FailsHalfway)]
        }
    }

    #[tokio::test]
    async fn a_failed_migration_leaves_neither_its_schema_nor_its_row() {
        let db =
            rg_db::connect_with_pool("sqlite::memory:", rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
                .await
                .expect("open an in-memory database");

        let error = up::<OneMigration>(&db, None)
            .await
            .expect_err("the migration fails");
        assert!(error.to_string().contains("stopped halfway"), "{error}");
        assert!(!SchemaManager::new(&db).has_table("half").await.unwrap());
        assert!(!is_recorded(&db, FailsHalfway.name()).await.unwrap());

        db.execute_unprepared("CREATE TABLE repaired (id INTEGER)")
            .await
            .unwrap();
        up::<OneMigration>(&db, None)
            .await
            .expect("the same migration applies once its obstacle is gone");
        assert!(is_recorded(&db, FailsHalfway.name()).await.unwrap());
    }

    /// A rebuild absent from the list fails loudly; a name on the list that no
    /// longer exists would just rot there.
    #[test]
    fn every_listed_rebuild_is_a_migration() {
        let names: Vec<String> = super::super::Migrator::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect();
        for rebuild in REBUILDS {
            assert!(
                names.iter().any(|name| name == rebuild),
                "{rebuild} is not a migration"
            );
        }
    }
}

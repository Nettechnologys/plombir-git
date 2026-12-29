//! Whether a SQLite database belongs to Plombir Git, asked before it becomes the
//! instance's own.
//!
//! `seaql_migrations` proves nothing by being there: SeaORM keeps a table of
//! that name for every program built on it. What tells them apart is the names
//! in it, and that the tables those migrations created are still there.

use std::collections::HashSet;

use anyhow::{Context, Result};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

/// Tables of the first migrations that nothing since has dropped or renamed, so
/// a database of any version has them.
const BASE_TABLES: [&str; 4] = ["users", "repositories", "issues", "pull_requests"];

/// Refuse a SQLite database this build could not serve after migrating it.
///
/// An older version passes with whatever part of the history it has: bringing
/// it forward is what the next start does. A newer one does not, because
/// neither its schema nor its data can be read by this build.
pub async fn refuse_a_foreign_database(db: &DatabaseConnection) -> Result<()> {
    let tables = column(db, "SELECT name FROM sqlite_master WHERE type = 'table'")
        .await
        .context("read the list of tables")?;
    let applied = if tables.contains("seaql_migrations") {
        column(db, "SELECT version FROM seaql_migrations")
            .await
            .context("read the applied migrations")?
    } else {
        HashSet::new()
    };
    anyhow::ensure!(
        !applied.is_empty(),
        "no Plombir Git migration was ever applied to it, so it is another program's database or \
         an empty one"
    );

    let known: HashSet<String> = crate::migration_names().into_iter().collect();
    let mut unknown: Vec<&str> = applied.difference(&known).map(String::as_str).collect();
    unknown.sort_unstable();
    anyhow::ensure!(
        unknown.len() < applied.len(),
        "none of the migrations applied to it is a Plombir Git one (`{}`), so it is another \
         program's database",
        unknown.first().copied().unwrap_or_default()
    );
    if let Some(newest) = unknown.last() {
        anyhow::bail!(
            "it was written by a newer version of Plombir Git: {} of its migrations are unknown to \
             this one, `{newest}` the latest. Use that version or a later one",
            unknown.len()
        );
    }

    let missing: Vec<&str> = BASE_TABLES
        .into_iter()
        .filter(|table| !tables.contains(*table))
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "it has a Plombir Git migration history but not the tables it created (missing: {}), so \
         it is an incomplete copy",
        missing.join(", ")
    );
    Ok(())
}

/// The first column of every row `sql` returns.
async fn column(db: &DatabaseConnection, sql: &str) -> Result<HashSet<String>> {
    db.query_all_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
        .await?
        .iter()
        .map(|row| Ok(row.try_get_by_index::<String>(0)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use sea_orm::ConnectionTrait;
    use sea_orm_migration::MigratorTrait;

    /// Every released schema is one `restore-db` has to take: the backup an
    /// operator has may be as old as the last time they needed it. Located by
    /// name, so a migration added later does not move the versions.
    #[tokio::test]
    async fn a_database_of_every_older_release_is_accepted() {
        let names = crate::migration_names();
        for (release, last) in [
            ("v0.1.0", "m20261010_000002_job_log_chunks"),
            ("v0.3.0", "m20261022_000003_imported_assignments"),
            ("v0.4.0", "m20261105_000001_notification_channels"),
            ("this version", names.last().unwrap().as_str()),
        ] {
            let steps = names
                .iter()
                .position(|name| name == last)
                .unwrap_or_else(|| panic!("{last} is still part of the history"))
                + 1;
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite://{}?mode=rwc", dir.path().join("old.db").display());
            let db = crate::connect_with_pool(&url, crate::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
                .await
                .unwrap();
            crate::migrations::Migrator::up(&db, Some(u32::try_from(steps).unwrap()))
                .await
                .unwrap();

            super::refuse_a_foreign_database(&db)
                .await
                .unwrap_or_else(|error| panic!("{release}: {error:#}"));

            db.execute_unprepared("DROP TABLE seaql_migrations")
                .await
                .unwrap();
            super::refuse_a_foreign_database(&db)
                .await
                .expect_err("tables without a history are not an instance");
            db.close().await.unwrap();
        }
    }
}

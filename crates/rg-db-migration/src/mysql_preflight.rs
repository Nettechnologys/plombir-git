//! What the migrations need of a MySQL or MariaDB server, asked before the first
//! of them runs (card_7dd3866bc73e).
//!
//! MySQL commits every statement that changes the schema, so a server that
//! refuses one halfway leaves a database between two versions. What it will
//! refuse is known ahead: whether it has a collation that tells `Feature` from
//! `feature`, and whether this user may create a trigger.
//!
//! The second is not a matter of privileges on the database. MySQL 8 writes a
//! binary log out of the box, and then lets nobody without `SUPER` create a
//! trigger unless `log_bin_trust_function_creators` is on. No narrower privilege
//! and no `DEFINER` changes that, on MariaDB neither.

use anyhow::{bail, Context, Result};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::SchemaManagerConnection;

use crate::migrations::case_sensitive_collation;

/// The last migration that creates a trigger on MySQL. A database that has it
/// needs the permission no more, so a server that works is never refused here.
const LAST_WITH_A_TRIGGER: &str = "m20261014_000004_repositories_name_fold_case";

/// The migration that needs a case-sensitive collation.
const NEEDS_THE_COLLATION: &str = "m20261226_000003_identifiers_keep_their_case_mysql";

/// The table the trigger is tried on. It is dropped again at once.
const TRIED_ON: &str = "plombir_git_trigger_check";

/// Refuse a server the pending migrations cannot finish on, with the database
/// as it was.
pub(crate) async fn refuse_unfit_server(db: &DatabaseConnection) -> Result<()> {
    if db.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    if !is_applied(db, NEEDS_THE_COLLATION).await? {
        case_sensitive_collation(&SchemaManagerConnection::Connection(db)).await?;
    }
    if is_applied(db, LAST_WITH_A_TRIGGER).await? || may_create_triggers(db).await? {
        return Ok(());
    }
    let command = if holds(db, "VERSION() LIKE '%MariaDB%'").await? {
        "SET GLOBAL log_bin_trust_function_creators = 1; and, so that it outlives a restart of \
         MariaDB, put log_bin_trust_function_creators = 1 under [mysqld] in its configuration"
    } else {
        "SET PERSIST log_bin_trust_function_creators = 1;"
    };
    bail!(
        "this database server does not let the user of the database create triggers, and the \
         migrations need them: its binary log is on and log_bin_trust_function_creators is off. \
         No migration has run. As an administrator of the database server run: {command} \
         Then start again. See `MySQL and MariaDB` in docs/install.md"
    )
}

/// Whether `condition` holds on the server.
async fn holds(db: &DatabaseConnection, condition: &str) -> Result<bool> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("SELECT 1 FROM DUAL WHERE {condition}"),
        ))
        .await
        .context("could not ask the database server what it allows")?;
    Ok(row.is_some())
}

async fn is_applied(db: &DatabaseConnection, migration: &str) -> Result<bool> {
    let recorded = "EXISTS (SELECT 1 FROM information_schema.TABLES \
                    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'seaql_migrations')";
    Ok(holds(db, recorded).await?
        && holds(
            db,
            &format!("EXISTS (SELECT 1 FROM seaql_migrations WHERE version = '{migration}')"),
        )
        .await?)
}

/// Whether this user may create a trigger. Tried rather than read from the
/// grants, which name the roles that are active and not what they hold; and only
/// on a server that could refuse.
async fn may_create_triggers(db: &DatabaseConnection) -> Result<bool> {
    let run = |sql: String| async move {
        // Unprepared: MySQL creates no trigger over the prepared protocol.
        db.execute_unprepared(&sql).await
    };
    let drop = format!("DROP TABLE IF EXISTS {TRIED_ON}");
    // Whatever the setting is now: an attempt that was cut off left it.
    run(drop.clone()).await?;
    if !holds(
        db,
        "@@log_bin = 1 AND @@log_bin_trust_function_creators = 0",
    )
    .await?
    {
        return Ok(true);
    }
    // With a key: a server may have `sql_require_primary_key` on.
    run(format!("CREATE TABLE {TRIED_ON} (id INT PRIMARY KEY)")).await?;
    let tried = run(format!(
        "CREATE TRIGGER {TRIED_ON} BEFORE INSERT ON {TRIED_ON} FOR EACH ROW SET NEW.id = NEW.id"
    ))
    .await;
    let dropped = run(drop).await;
    match tried {
        Ok(_) => {
            dropped?;
            Ok(true)
        }
        // ER_BINLOG_CREATE_ROUTINE_NEED_SUPER.
        Err(error) if error.to_string().contains("1419 (HY000)") => Ok(false),
        Err(error) => Err(error).context("this database user cannot create a trigger"),
    }
}

#[cfg(test)]
mod tests {
    use super::LAST_WITH_A_TRIGGER;

    /// A later one would run into the refusal halfway on a server whose setting
    /// was turned off after the installation.
    #[test]
    fn no_later_migration_creates_a_trigger() {
        let names = crate::migration_names();
        let last = names
            .iter()
            .position(|name| name == LAST_WITH_A_TRIGGER)
            .expect("the migration is still there");
        let creates = |name: &str| {
            let path = format!("{}/src/migrations/{name}.rs", env!("CARGO_MANIFEST_DIR"));
            std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {path}: {error}"))
                .contains("CREATE TRIGGER")
        };
        assert!(creates(LAST_WITH_A_TRIGGER));
        let later: Vec<_> = names[last + 1..]
            .iter()
            .filter(|name| creates(name))
            .collect();
        assert!(
            later.is_empty(),
            "name the last of these in LAST_WITH_A_TRIGGER: {later:?}"
        );
    }
}

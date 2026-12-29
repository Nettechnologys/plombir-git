//! MySQL told `Feature` from `feature` nowhere (card_4ca2a54bcbd1).
//!
//! A string column takes the database's default collation there, and every
//! default folds the case. So `head_branch = 'Feature'` matched the pull
//! request of `feature` and a push to one branch changed what the other would
//! merge; a second branch rule, release, file lock or package whose name
//! differed only in case was refused by the unique index. PostgreSQL and
//! SQLite compare the text as it is, and need nothing here.
//!
//! [`IDENTIFIERS`] is every column that is compared in SQL and holds a name
//! somebody else tells apart by case: git refs, paths, CI names a workflow
//! chooses, package coordinates, ids and fingerprints of external systems. It
//! leaves out on purpose:
//! - accounts, organizations, repositories, addresses and LDAP uids, which are
//!   one whatever their case on every backend;
//! - digests, uuids and names whose door accepts one case only.
//!
//! **Why not a `_bin` collation.** The server marks such a column with the
//! `BINARY` flag, sqlx 0.8 takes the flag for `VARBINARY`, and reading it into
//! a `String` fails — every query of the table would. `utf8mb4_0900_as_cs`
//! compares letters, accents and case and carries no flag. What it still
//! equates are spellings Unicode itself calls equivalent (a composed and a
//! decomposed `é`) and characters with no weight (a zero-width space); the
//! default collation equated those as well.
//!
//! It separates names MySQL's default joined and joins none that were apart, so
//! no unique index has a reason to refuse the rebuild.

use std::collections::BTreeSet;

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const IDENTIFIERS: &[(&str, &[&str])] = &[
    ("agent_runs", &["trigger_key"]),
    ("ci_schedule_ticks", &["workflow", "cron"]),
    ("commit_signing_keys", &["fingerprint"]),
    ("commit_statuses", &["context"]),
    ("deploy_keys", &["fingerprint"]),
    ("lfs_locks", &["path", "ref_name"]),
    ("npm_dist_tags", &["tag"]),
    ("oauth_accounts", &["provider_user_id"]),
    ("oci_tag", &["tag"]),
    ("package_files", &["filename", "storage_path"]),
    (
        "package_versions",
        &["version", "protocol_version_key", "protocol_variant_key"],
    ),
    ("packages", &["name"]),
    ("passkey_credentials", &["credential_id"]),
    ("pipeline_concurrency_locks", &["group_name"]),
    (
        "pipelines",
        &[
            "ref_name",
            "base_branch",
            "head_branch",
            "concurrency_group",
            "schedule_workflow",
        ],
    ),
    ("protected_branches", &["branch_name"]),
    ("protected_tags", &["pattern"]),
    ("pull_requests", &["head_branch", "base_branch"]),
    ("releases", &["tag_name", "target_commitish"]),
    ("ssh_keys", &["fingerprint"]),
    ("webauthn_ceremony_spend", &["ceremony_id"]),
    ("wiki_pages", &["title"]),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        keep_the_case_of(manager, IDENTIFIERS).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Going back to a folding collation would refuse the names this one
        // lets live side by side.
        Ok(())
    }
}

/// Give the `(table, columns)` of `identifiers` the case-sensitive collation on
/// MySQL; one statement a table, and none for a table that has it.
pub(super) async fn keep_the_case_of(
    manager: &SchemaManager<'_>,
    identifiers: &[(&str, &[&str])],
) -> Result<(), DbErr> {
    if manager.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    let db = manager.get_connection();
    let collation = case_sensitive_collation(db).await?;
    // Every table is read before the first one is changed: MySQL would keep the
    // changes made before an error.
    let mut statements = Vec::new();
    for (table, columns) in identifiers {
        // A table already rebuilt by an interrupted run is not rebuilt again.
        let folded = columns_in_another_collation(db, table, collation).await?;
        if !columns.iter().any(|column| folded.contains(*column)) {
            continue;
        }
        let created = create_table_statement(db, table).await?;
        let changes = columns
            .iter()
            .filter(|column| folded.contains(**column))
            .map(|column| {
                let definition = with_collation(&created, column, collation).ok_or_else(|| {
                    DbErr::Custom(format!(
                        "SHOW CREATE TABLE `{table}` does not describe column `{column}`"
                    ))
                })?;
                Ok(format!("MODIFY COLUMN `{column}` {definition}"))
            })
            .collect::<Result<Vec<_>, DbErr>>()?;
        statements.push(format!("ALTER TABLE `{table}` {}", changes.join(", ")));
    }
    for statement in statements {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

/// The collation to compare identifiers in: MySQL's own, or MariaDB's
/// equivalent, which has another name.
///
/// A server with neither is refused. Its pull requests would go on being
/// changed by pushes to other branches, and a migration recorded as applied
/// would never be tried again after the server is upgraded.
pub(crate) async fn case_sensitive_collation(
    db: &SchemaManagerConnection<'_>,
) -> Result<&'static str, DbErr> {
    for (collation, query) in [
        (
            "utf8mb4_0900_as_cs",
            "SELECT 1 FROM information_schema.COLLATIONS \
             WHERE COLLATION_NAME = 'utf8mb4_0900_as_cs'",
        ),
        (
            "utf8mb4_uca1400_as_cs",
            "SELECT 1 FROM information_schema.COLLATIONS \
             WHERE COLLATION_NAME IN ('uca1400_as_cs', 'utf8mb4_uca1400_as_cs')",
        ),
    ] {
        let found = db
            .query_one_raw(Statement::from_string(DatabaseBackend::MySql, query))
            .await?;
        if found.is_some() {
            return Ok(collation);
        }
    }
    Err(DbErr::Custom(
        "this database server has no case-sensitive Unicode collation, so it cannot tell branch \
         `Feature` from `feature`; MySQL 8.0 or MariaDB 10.10.1 is the oldest that has one"
            .to_owned(),
    ))
}

pub(super) async fn columns_in_another_collation(
    db: &SchemaManagerConnection<'_>,
    table: &str,
    collation: &str,
) -> Result<BTreeSet<String>, DbErr> {
    db.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::MySql,
        "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
           AND COLLATION_NAME IS NOT NULL AND COLLATION_NAME <> ?",
        [table.into(), collation.into()],
    ))
    .await?
    .iter()
    .map(|row| text(row, 0))
    .collect()
}

async fn create_table_statement(
    db: &SchemaManagerConnection<'_>,
    table: &str,
) -> Result<String, DbErr> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("SHOW CREATE TABLE `{table}`"),
        ))
        .await?
        .ok_or_else(|| DbErr::Custom(format!("SHOW CREATE TABLE `{table}` answered nothing")))?;
    text(&row, 1)
}

/// MySQL hands some catalogue columns over as bytes, depending on its version.
fn text(row: &sea_orm::QueryResult, index: usize) -> Result<String, DbErr> {
    row.try_get_by_index::<String>(index).or_else(|_| {
        let bytes: Vec<u8> = row.try_get_by_index(index)?;
        String::from_utf8(bytes).map_err(|error| DbErr::Custom(error.to_string()))
    })
}

/// The definition of `column` as `SHOW CREATE TABLE` spells it, in `collation`.
///
/// `MODIFY COLUMN` replaces the whole definition: whatever it does not repeat —
/// `NOT NULL`, the default, a comment — is dropped. Taking the server's own
/// words keeps all of it, however the column got there.
fn with_collation(create_table: &str, column: &str, collation: &str) -> Option<String> {
    let name = format!("`{column}` ");
    let line = create_table
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(&name))?;
    let definition = line.strip_suffix(',').unwrap_or(line);
    let (kind, mut rest) = definition.split_once(' ').unwrap_or((definition, ""));
    // The server prints both right after the type, in this order, and omits
    // what the table's default already says.
    for clause in ["CHARACTER SET ", "COLLATE "] {
        if let Some(named) = rest.strip_prefix(clause) {
            rest = named.split_once(' ').map_or("", |(_, rest)| rest);
        }
    }
    let definition = format!("{kind} CHARACTER SET utf8mb4 COLLATE {collation} {rest}");
    Some(definition.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: &str = "CREATE TABLE `releases` (\n\
        \x20 `id` bigint NOT NULL AUTO_INCREMENT,\n\
        \x20 `tag_name` varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NOT NULL,\n\
        \x20 `target_commitish` varchar(255) COLLATE utf8mb4_unicode_ci NOT NULL DEFAULT 'main',\n\
        \x20 `base_branch` text,\n\
        \x20 `path` varchar(512) NOT NULL COMMENT 'a, b',\n\
        \x20 `last` text COLLATE utf8mb4_unicode_ci\n\
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci";

    /// What `MODIFY COLUMN` does not repeat, the server forgets.
    #[test]
    fn a_column_keeps_everything_but_its_collation() {
        let modified = |column| with_collation(CREATED, column, "new_cs");
        assert_eq!(
            modified("tag_name").as_deref(),
            Some("varchar(255) CHARACTER SET utf8mb4 COLLATE new_cs NOT NULL")
        );
        assert_eq!(
            modified("target_commitish").as_deref(),
            Some("varchar(255) CHARACTER SET utf8mb4 COLLATE new_cs NOT NULL DEFAULT 'main'")
        );
        assert_eq!(
            modified("base_branch").as_deref(),
            Some("text CHARACTER SET utf8mb4 COLLATE new_cs")
        );
        assert_eq!(
            modified("path").as_deref(),
            Some("varchar(512) CHARACTER SET utf8mb4 COLLATE new_cs NOT NULL COMMENT 'a, b'")
        );
        assert_eq!(
            modified("last").as_deref(),
            Some("text CHARACTER SET utf8mb4 COLLATE new_cs")
        );
        assert_eq!(modified("tag"), None);
    }
}

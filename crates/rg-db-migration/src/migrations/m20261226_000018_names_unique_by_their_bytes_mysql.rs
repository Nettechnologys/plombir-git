//! On MySQL two names that only look the same could not both exist
//! (card_0abda51b2004).
//!
//! The collation of a name's column (`m20261226_000003`, `_000017`) tells `Feature` from
//! `feature`. It still takes `é` in one code point for `é` in two, and does not
//! see a zero-width space, so the unique index over the column refused the
//! second of two such branch rules, tags, files or packages. PostgreSQL and
//! SQLite compare the bytes and accept both.
//!
//! The columns stay as they are: under a `_bin` collation sqlx 0.8 reads them as
//! bytes and refuses the `String`. Next to each goes a generated
//! `<column>_exact` with its bytes, and the unique index goes over that. It is
//! `VIRTUAL`, so the table is not rebuilt for it and only the index holds the
//! value. The old index stays, no longer unique: `rg_db::exact` finds a name
//! through it, and a foreign key may rest on it.
//!
//! At no moment is a table without a unique index: the new one is there before
//! the old one gives its uniqueness up. Whatever the old one kept apart differs
//! in its bytes, so the new one has nothing to refuse.
//!
//! [`TABLES`] leaves out the names that are ASCII by construction (a digest, a
//! cron line, an OCI tag); the smoke test that reads the schema back lists them.
//!
//! **MariaDB** indexes a virtual column too, but rebuilds the whole table for
//! any change to one that has such an index. There the changes of a table are
//! one statement, which is one rebuild instead of three.

use sea_orm::DatabaseBackend;
use sea_orm_migration::prelude::*;

use super::resumable::{index_definition, index_shape, read, taken, text};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct Names {
    table: &'static str,
    /// The columns whose bytes count.
    exact: &'static [&'static str],
    /// The unique indexes they are in.
    indexes: &'static [(&'static str, &'static [&'static str])],
}

const TABLES: &[Names] = &[
    Names {
        table: "protected_branches",
        exact: &["branch_name"],
        indexes: &[(
            "idx_protected_branches_repo_branch",
            &["repo_id", "branch_name"],
        )],
    },
    Names {
        table: "protected_tags",
        exact: &["pattern"],
        indexes: &[("uq_protected_tags_repo_pattern", &["repo_id", "pattern"])],
    },
    Names {
        table: "releases",
        exact: &["tag_name"],
        indexes: &[("idx_releases_repo_tag_unique", &["repo_id", "tag_name"])],
    },
    Names {
        table: "commit_statuses",
        exact: &["context"],
        indexes: &[(
            "idx_commit_statuses_repo_sha_context_unique",
            &["repo_id", "sha", "context"],
        )],
    },
    Names {
        table: "packages",
        exact: &["name", "protocol_name_key"],
        indexes: &[
            (
                "idx_package_registry_name",
                &["package_registry_id", "name"],
            ),
            (
                "uq_packages_registry_protocol_name_key",
                &["package_registry_id", "protocol_name_key"],
            ),
        ],
    },
    Names {
        table: "package_versions",
        exact: &["version", "protocol_variant_key", "protocol_version_key"],
        indexes: &[
            (
                "uq_package_versions_package_version_variant",
                &["package_id", "version", "protocol_variant_key"],
            ),
            (
                "uq_package_versions_package_protocol_version_key",
                &["package_id", "protocol_version_key"],
            ),
        ],
    },
    Names {
        table: "package_files",
        exact: &["filename"],
        indexes: &[(
            "uq_package_files_version_filename",
            &["version_id", "filename"],
        )],
    },
    Names {
        table: "npm_dist_tags",
        exact: &["tag"],
        indexes: &[("uq_npm_dist_tags_package_tag", &["package_id", "tag"])],
    },
    Names {
        table: "lfs_locks",
        exact: &["path"],
        indexes: &[("uq_lfs_locks_repo_path", &["repo_id", "path"])],
    },
    Names {
        table: "ci_schedule_ticks",
        exact: &["workflow"],
        indexes: &[(
            "idx_ci_schedule_ticks_key",
            &["repo_id", "workflow", "cron"],
        )],
    },
    Names {
        table: "imported_objects",
        exact: &["source_id"],
        indexes: &[(
            "uq_imported_objects_source",
            &["repo_id", "origin", "source_repo_id", "kind", "source_id"],
        )],
    },
    Names {
        table: "sso_providers",
        exact: &["slug"],
        // Nobody named it, so the server called it by its first column.
        indexes: &[("slug", &["slug"])],
    },
    Names {
        table: "oauth_accounts",
        exact: &["provider", "provider_user_id"],
        indexes: &[(
            "uq_oauth_accounts_provider_uid",
            &["provider", "provider_user_id"],
        )],
    },
    Names {
        table: "ci_environments",
        exact: &["name"],
        indexes: &[("uq_ci_environments_repo_name", &["repo_id", "name"])],
    },
    Names {
        table: "teams",
        exact: &["name"],
        indexes: &[("org_id", &["org_id", "name"])],
    },
    Names {
        table: "wiki_pages",
        exact: &["title"],
        indexes: &[("idx_wiki_repo_title", &["repo_id", "title"])],
    },
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() != DatabaseBackend::MySql {
            return Ok(());
        }
        // Every table is looked at before the first one is changed: a refusal
        // leaves the database as it was.
        let mut changes = Vec::new();
        for names in TABLES {
            changes.push((names.table, missing(manager, names).await?));
        }
        let version = one_text(manager, "SELECT VERSION()").await?;
        let is_mariadb = version.is_some_and(|version| version.contains("MariaDB"));
        for (table, clauses) in changes {
            // MySQL adds a virtual column and an index over it in place, but
            // copies the table when both come in one statement.
            let statements = match is_mariadb {
                true if !clauses.is_empty() => vec![clauses.join(", ")],
                _ => clauses,
            };
            for clause in statements {
                manager
                    .get_connection()
                    .execute_unprepared(&format!("ALTER TABLE `{table}` {clause}"))
                    .await?;
            }
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // The old index would refuse the names accepted since.
        Ok(())
    }
}

/// What `names.table` still lacks, as clauses of an `ALTER TABLE`, in order.
async fn missing(manager: &SchemaManager<'_>, names: &Names) -> Result<Vec<String>, DbErr> {
    let table = names.table;
    let mut clauses = Vec::new();
    for column in names.exact {
        let bytes = octets(manager, table, column).await?;
        let wanted = format!("varbinary({bytes}) virtual generated as cast({column} as binary)");
        match generated_column(manager, table, &format!("{column}_exact")).await? {
            None => clauses.push(format!(
                "ADD COLUMN `{column}_exact` VARBINARY({bytes}) \
                 GENERATED ALWAYS AS (CAST(`{column}` AS BINARY)) VIRTUAL"
            )),
            Some(found) if found == wanted => {}
            Some(found) => {
                let what = format!("column `{column}_exact` of `{table}`");
                return Err(taken(&what, &found, &wanted));
            }
        }
    }
    for (index, columns) in names.indexes {
        let exact: Vec<String> = columns
            .iter()
            .map(|column| match names.exact.contains(column) {
                true => format!("{column}_exact"),
                false => (*column).to_owned(),
            })
            .collect();
        let (exact, plain) = (exact.join(", "), columns.join(", "));
        let shape = |name: String| async move {
            let found = index_definition(manager, table, &name).await?;
            Ok::<_, DbErr>(found.map(|found| index_shape(&found)))
        };

        let wanted = format!("UNIQUE ({exact})");
        match shape(format!("{index}_exact")).await? {
            None => clauses.push(format!("ADD UNIQUE INDEX `{index}_exact` ({exact})")),
            Some(found) if found == wanted => {}
            Some(found) => {
                let what = format!("index `{index}_exact` on `{table}`");
                return Err(taken(&what, &found, &wanted));
            }
        }
        let wanted = format!("({plain})");
        match shape((*index).to_owned()).await? {
            None => clauses.push(format!("ADD INDEX `{index}` ({plain})")),
            Some(found) if found == wanted => {}
            Some(found) if found == format!("UNIQUE ({plain})") => clauses.push(format!(
                "DROP INDEX `{index}`, ADD INDEX `{index}` ({plain})"
            )),
            Some(found) => {
                return Err(taken(
                    &format!("index `{index}` on `{table}`"),
                    &found,
                    &wanted,
                ));
            }
        }
    }
    Ok(clauses)
}

/// How many bytes the text of `table.column` can take.
async fn octets(manager: &SchemaManager<'_>, table: &str, column: &str) -> Result<String, DbErr> {
    let query = format!(
        "SELECT CAST(CHARACTER_OCTET_LENGTH AS CHAR) FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' AND COLUMN_NAME = '{column}'"
    );
    one_text(manager, &query).await?.ok_or_else(|| {
        DbErr::Migration(format!(
            "`{table}` has no text column `{column}` to compare"
        ))
    })
}

/// How the catalogue describes `table.column`, in the words [`missing`] uses.
/// Both servers write the cast to bytes as `cast(... as char charset binary)`.
async fn generated_column(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
) -> Result<Option<String>, DbErr> {
    let query = format!(
        "SELECT CONCAT(COLUMN_TYPE, ' ', EXTRA, ' as ', COALESCE(GENERATION_EXPRESSION, '')) \
         FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' AND COLUMN_NAME = '{column}'"
    );
    let found = one_text(manager, &query).await?;
    Ok(found.map(|found| {
        found
            .to_lowercase()
            .replace('`', "")
            .replace(" as char charset binary)", " as binary)")
    }))
}

async fn one_text(manager: &SchemaManager<'_>, query: &str) -> Result<Option<String>, DbErr> {
    match read(manager, query.to_owned()).await?.first() {
        Some(row) => text(row, 0),
        None => Ok(None),
    }
}

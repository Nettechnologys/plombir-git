//! One package per name its protocol cannot tell apart (card_a48dd90ec1c0).
//!
//! `(package_registry_id, name)` is unique as text. Cargo, NuGet and PyPI find a
//! package whatever the case of its name, PyPI whatever its separators, so
//! `Demo.Lib` and `demo.lib` were two rows of which a client saw one. The new
//! column holds the name as the protocol compares it
//! ([`crate::package_name_key`]), and the unique index holds publishers to it,
//! on however many servers they arrive at once.
//!
//! **Names that already collide.** Nothing is merged or deleted. The oldest
//! package gets the key and takes releases under any new spelling; every other
//! one keeps its row with no key, and each is named in the log. The registry reads the rows
//! without a key as further spellings of the package that has theirs, so a
//! client is offered the versions of all of them, and each is still listed and
//! deleted under its own name.

use std::collections::HashMap;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, Statement, Value};

use super::m20261226_000003_identifiers_keep_their_case_mysql::{
    case_sensitive_collation, columns_in_another_collation,
};
use super::resumable::{add_column_if_absent, create_index_if_absent, has_this_column, taken};
use crate::package_name_key::package_name_key;

const UNIQUE_INDEX: &str = "uq_packages_registry_protocol_name_key";

#[derive(DeriveMigrationName)]
pub struct Migration;

struct PackageRow {
    id: i64,
    registry_id: i64,
    name: String,
    /// `None` for a row whose registry is gone.
    package_type: Option<String>,
    key: Option<String>,
}

async fn package_rows(db: &SchemaManagerConnection<'_>) -> Result<Vec<PackageRow>, DbErr> {
    db.query_all(Statement::from_string(
        db.get_database_backend(),
        "SELECT p.id, p.package_registry_id, p.name, p.protocol_name_key, pr.package_type \
         FROM packages p \
         LEFT JOIN package_registry pr ON pr.id = p.package_registry_id \
         ORDER BY p.id",
    ))
    .await?
    .into_iter()
    .map(|row| {
        Ok(PackageRow {
            id: row.try_get("", "id")?,
            registry_id: row.try_get("", "package_registry_id")?,
            name: row.try_get("", "name")?,
            package_type: row.try_get("", "package_type")?,
            key: row.try_get("", "protocol_name_key")?,
        })
    })
    .collect()
}

async fn backfill_keys(db: &SchemaManagerConnection<'_>) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let mut oldest: HashMap<(i64, String), (i64, String)> = HashMap::new();
    for row in package_rows(db).await? {
        let key = package_name_key(row.package_type.as_deref().unwrap_or_default(), &row.name);
        let key = match oldest.get(&(row.registry_id, key.clone())) {
            None => {
                oldest.insert((row.registry_id, key.clone()), (row.id, row.name.clone()));
                Some(key)
            }
            Some((oldest_id, oldest_name)) => {
                tracing::warn!(
                    package_type = row.package_type.as_deref(),
                    package_registry_id = row.registry_id,
                    package_id = row.id,
                    package = %row.name,
                    oldest_package_id = oldest_id,
                    oldest_package = %oldest_name,
                    "two packages have one name for the clients of this registry; both are kept \
                     and their versions are offered together, the ones under the name a client \
                     asks for first. Publish the versions still in use under one name and delete \
                     the others"
                );
                None
            }
        };
        if key == row.key {
            continue;
        }
        db.execute(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(
                backend,
                "UPDATE packages SET protocol_name_key = ? WHERE id = ?",
            ),
            [Value::from(key), Value::from(row.id)],
        ))
        .await?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_table("packages").await? || !manager.has_table("package_registry").await? {
            return Ok(());
        }
        let db = manager.get_connection();
        let mut key = ColumnDef::new(Packages::ProtocolNameKey);
        key.string().null();
        if manager.get_database_backend() == DatabaseBackend::MySql {
            // The names of the other protocols go in as they are written, so
            // the column has to keep their case like `name` itself. The helpers
            // leave the collation out of their comparison; here it decides
            // which names are one.
            let collation = case_sensitive_collation(db).await?;
            if has_this_column(manager, "packages", &key, None).await? {
                let folded = columns_in_another_collation(db, "packages", collation).await?;
                if folded.contains("protocol_name_key") {
                    return Err(taken(
                        "column `protocol_name_key` of `packages`",
                        "varchar(255) in another collation",
                        &format!("varchar(255) COLLATE {collation}"),
                    ));
                }
            } else {
                db.execute_unprepared(&format!(
                    "ALTER TABLE `packages` ADD COLUMN `protocol_name_key` varchar(255) \
                     CHARACTER SET utf8mb4 COLLATE {collation} NULL"
                ))
                .await?;
            }
        } else {
            add_column_if_absent(manager, Packages::Table, &mut key).await?;
        }
        // Before the keys: an index of this name that is not this one stops the
        // migration, and MySQL would keep the keys written until then.
        create_index_if_absent(
            manager,
            Packages::Table,
            UNIQUE_INDEX,
            Index::create()
                .unique()
                .col(Packages::PackageRegistryId)
                .col(Packages::ProtocolNameKey)
                .to_owned(),
        )
        .await?;
        backfill_keys(db).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index("packages", UNIQUE_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(UNIQUE_INDEX)
                        .table(Packages::Table)
                        .to_owned(),
                )
                .await?;
        }
        if manager.has_column("packages", "protocol_name_key").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(Packages::Table)
                        .drop_column(Packages::ProtocolNameKey)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Iden)]
enum Packages {
    Table,
    PackageRegistryId,
    ProtocolNameKey,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::sea_orm::Database;

    /// Every package is still there, the oldest of each name has the key, and a
    /// second run — what an interrupted start does — changes nothing.
    #[tokio::test]
    async fn colliding_packages_are_kept_and_the_oldest_has_the_key() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE package_registry (id BIGINT PRIMARY KEY, package_type VARCHAR(255) NOT NULL);\
             CREATE TABLE packages (id BIGINT PRIMARY KEY, package_registry_id BIGINT NOT NULL, name VARCHAR(255) NOT NULL);\
             INSERT INTO package_registry (id, package_type) VALUES (1, 'nuget'), (2, 'pypi'), (3, 'npm'), (4, 'nuget');\
             INSERT INTO packages (id, package_registry_id, name) VALUES \
             (12, 1, 'Demo.Lib'), (11, 1, 'demo.lib'), (13, 1, 'DEMO.LIB'), (14, 1, 'Other'), \
             (21, 2, 'Demo_Lib'), (22, 2, 'demo-lib'), \
             (31, 3, 'JSONStream'), (32, 3, 'jsonstream'), \
             (41, 4, 'Demo.Lib'), \
             (51, 9, 'Orphan');",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(&db);

        for run in 0..2 {
            Migration.up(&manager).await.unwrap();
            let keys: Vec<(i64, Option<String>)> = package_rows(manager.get_connection())
                .await
                .unwrap()
                .into_iter()
                .map(|row| (row.id, row.key))
                .collect();
            let key = |key: &str| Some(key.to_owned());
            assert_eq!(
                keys,
                [
                    (11, key("demo.lib")),
                    (12, None),
                    (13, None),
                    (14, key("other")),
                    (21, key("demo-lib")),
                    (22, None),
                    (31, key("JSONStream")),
                    (32, key("jsonstream")),
                    (41, key("demo.lib")),
                    (51, key("Orphan")),
                ],
                "run {run}"
            );
        }
        assert!(manager.has_index("packages", UNIQUE_INDEX).await.unwrap());

        Migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("packages", "protocol_name_key")
            .await
            .unwrap());
    }
}

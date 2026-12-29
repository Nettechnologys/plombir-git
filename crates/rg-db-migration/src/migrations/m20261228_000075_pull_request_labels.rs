//! Pull request labels junction table (`pr_labels`) and backfill from the
//! legacy `pull_requests.labels` JSON text column (card_0c40fd9712de).
//!
//! # Why `pull_requests.labels` is kept on disk
//!
//! Earlier releases (`<= v0.5.1`) wrote imported pull request label names as a
//! JSON array in `pull_requests.labels` while normal PR writes left it `NULL`.
//! This migration copies every name into the normalized `pr_labels` table
//! (reusing an existing repository label by exact name, or creating one with
//! the schema default color `#ffffff` when absent, matching import semantics).
//!
//! The old `pull_requests.labels` column is deliberately **not** dropped here:
//! dropping a column on SQLite/MySQL rewrites the table and makes rolling back
//! to v0.5.1 destructive. Production code stops reading and writing
//! `pull_requests.labels` and treats `pr_labels` as the sole owner.
//!
//! # Resumability
//!
//! Every DDL step uses `create_table_if_absent` / `create_index_if_absent`, and
//! the backfill checks existing `labels` and `pr_labels` rows before every
//! insert. Stopping after any statement and restarting is safe on SQLite,
//! PostgreSQL, MySQL, and MariaDB.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend, Statement};

use super::resumable::{create_index_if_absent, create_table_if_absent};

/// Maximum length of `labels.name` (`VARCHAR(255)` on MySQL), matching
/// `rg_core::text_limits::MAX_LINE_CHARS` and `rg_core::import::names::cut`.
const MAX_LABEL_NAME_CHARS: usize = 255;

/// Default label color from `m20260508_000003_create_labels` when backfilling
/// a label name that did not yet have a row in `labels`.
const DEFAULT_LABEL_COLOR: &str = "#ffffff";

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261228_000075_pull_request_labels"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_table_if_absent(
            manager,
            &Table::create()
                .table(PrLabels::Table)
                .col(
                    ColumnDef::new(PrLabels::Id)
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(ColumnDef::new(PrLabels::PrId).big_integer().not_null())
                .col(ColumnDef::new(PrLabels::LabelId).big_integer().not_null())
                .col(
                    ColumnDef::new(PrLabels::CreatedAt)
                        .timestamp_with_time_zone()
                        .not_null(),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_pr_labels_pr_id")
                        .from(PrLabels::Table, PrLabels::PrId)
                        .to(PullRequests::Table, PullRequests::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_pr_labels_label_id")
                        .from(PrLabels::Table, PrLabels::LabelId)
                        .to(Labels::Table, Labels::Id)
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;

        create_index_if_absent(
            manager,
            PrLabels::Table,
            "idx_pr_labels_pr_label_unique",
            Index::create()
                .col(PrLabels::PrId)
                .col(PrLabels::LabelId)
                .unique()
                .to_owned(),
        )
        .await?;

        create_index_if_absent(
            manager,
            PrLabels::Table,
            "idx_pr_labels_label_id",
            Index::create().col(PrLabels::LabelId).to_owned(),
        )
        .await?;

        if manager.has_table("pull_requests").await?
            && manager.has_column("pull_requests", "labels").await?
        {
            backfill_pr_labels(manager).await?;
        }

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // `pull_requests.labels` was never modified or removed, so dropping
        // `pr_labels` restores the pre-migration schema cleanly.
        manager
            .drop_table(Table::drop().table(PrLabels::Table).if_exists().to_owned())
            .await
    }
}

fn truncate_label_name(name: &str) -> String {
    if name.chars().count() <= MAX_LABEL_NAME_CHARS {
        name.to_string()
    } else {
        name.chars().take(MAX_LABEL_NAME_CHARS).collect()
    }
}

async fn backfill_pr_labels(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let backend = db.get_database_backend();

    // Load all existing repository labels in Rust so `(repo_id, name)` lookup
    // is exact (case-sensitive) on every database backend.
    let label_rows = db
        .query_all(Statement::from_string(
            backend,
            "SELECT id, repo_id, name FROM labels".to_string(),
        ))
        .await?;
    let mut label_ids: HashMap<(i64, String), i64> = HashMap::with_capacity(label_rows.len());
    for row in label_rows {
        let id: i64 = row.try_get("", "id")?;
        let repo_id: i64 = row.try_get("", "repo_id")?;
        let name: String = row.try_get("", "name")?;
        label_ids.insert((repo_id, name), id);
    }

    // Load already-migrated links so re-running after a mid-migration stop
    // inserts only what is still missing.
    let existing_rows = db
        .query_all(Statement::from_string(
            backend,
            "SELECT pr_id, label_id FROM pr_labels".to_string(),
        ))
        .await?;
    let mut existing: HashSet<(i64, i64)> = HashSet::with_capacity(existing_rows.len());
    for row in existing_rows {
        existing.insert((
            row.try_get::<i64>("", "pr_id")?,
            row.try_get::<i64>("", "label_id")?,
        ));
    }

    let pr_rows = db
        .query_all(Statement::from_string(
            backend,
            "SELECT id, repo_id, labels FROM pull_requests WHERE labels IS NOT NULL ORDER BY id ASC"
                .to_string(),
        ))
        .await?;

    // Parse and validate every legacy row before mutating the database so a
    // malformed JSON value fails cleanly without partial writes.
    let mut parsed: Vec<(i64, i64, Vec<String>)> = Vec::with_capacity(pr_rows.len());
    for row in pr_rows {
        let pr_id: i64 = row.try_get("", "id")?;
        let repo_id: i64 = row.try_get("", "repo_id")?;
        let raw: String = row.try_get("", "labels")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let names: Vec<String> = serde_json::from_str(trimmed).map_err(|error| {
            DbErr::Custom(format!(
                "cannot migrate pull_requests.labels: pull request {pr_id} contains invalid label JSON: {error}"
            ))
        })?;
        let mut seen_names = HashSet::new();
        let cleaned: Vec<String> = names
            .into_iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| truncate_label_name(&name))
            .filter(|name| seen_names.insert(name.clone()))
            .collect();
        if !cleaned.is_empty() {
            parsed.push((pr_id, repo_id, cleaned));
        }
    }

    let now = Utc::now();
    for (pr_id, repo_id, names) in parsed {
        for name in names {
            let label_id = if let Some(&id) = label_ids.get(&(repo_id, name.clone())) {
                id
            } else {
                let id = insert_missing_label(db, backend, repo_id, &name, now).await?;
                label_ids.insert((repo_id, name), id);
                id
            };

            if existing.insert((pr_id, label_id)) {
                db.execute(Statement::from_sql_and_values(
                    backend,
                    match backend {
                        DbBackend::Postgres => {
                            "INSERT INTO pr_labels (pr_id, label_id, created_at) VALUES ($1, $2, $3)"
                        }
                        _ => {
                            "INSERT INTO pr_labels (pr_id, label_id, created_at) VALUES (?, ?, ?)"
                        }
                    },
                    [pr_id.into(), label_id.into(), now.into()],
                ))
                .await?;
            }
        }
    }

    Ok(())
}

async fn insert_missing_label(
    db: &SchemaManagerConnection<'_>,
    backend: DbBackend,
    repo_id: i64,
    name: &str,
    now: chrono::DateTime<Utc>,
) -> Result<i64, DbErr> {
    db.execute(Statement::from_sql_and_values(
        backend,
        match backend {
            DbBackend::Postgres => {
                "INSERT INTO labels (repo_id, name, color, description, created_at, updated_at) \
                 VALUES ($1, $2, $3, NULL, $4, $5)"
            }
            _ => {
                "INSERT INTO labels (repo_id, name, color, description, created_at, updated_at) \
                 VALUES (?, ?, ?, NULL, ?, ?)"
            }
        },
        [
            repo_id.into(),
            name.into(),
            DEFAULT_LABEL_COLOR.into(),
            now.into(),
            now.into(),
        ],
    ))
    .await?;

    let row = db
        .query_one(Statement::from_sql_and_values(
            backend,
            match backend {
                DbBackend::Postgres => "SELECT id FROM labels WHERE repo_id = $1 AND name = $2",
                _ => "SELECT id FROM labels WHERE repo_id = ? AND name = ?",
            },
            [repo_id.into(), name.into()],
        ))
        .await?
        .ok_or_else(|| {
            DbErr::Custom(format!(
                "inserted missing label {name:?} in repository {repo_id}, but could not read its id"
            ))
        })?;
    row.try_get("", "id")
}

#[derive(DeriveIden)]
enum PrLabels {
    Table,
    Id,
    PrId,
    LabelId,
    CreatedAt,
}

#[derive(DeriveIden)]
enum PullRequests {
    Table,
    Id,
}

#[derive(DeriveIden)]
enum Labels {
    Table,
    Id,
}

#[cfg(test)]
#[path = "m20261228_000075_pull_request_labels_tests.rs"]
mod tests;

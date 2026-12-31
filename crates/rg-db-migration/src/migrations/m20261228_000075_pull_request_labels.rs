//! Pull request labels junction table (`pr_labels`) and backfill from the
//! legacy `pull_requests.labels` JSON text column (card_0c40fd9712de).
//!
//! # Why `pull_requests.labels` is kept on disk
//!
//! Earlier releases (`<= v0.5.1`) wrote imported pull request label names as a
//! JSON array in `pull_requests.labels` while normal PR writes left it `NULL`.
//! This migration copies every name into the normalized `pr_labels` table
//! (reusing an existing repository label when the database considers the name
//! equal to an existing row in `labels`, or creating one with the schema
//! default color `#ffffff` when absent, matching import semantics).
//!
//! The old `pull_requests.labels` column is deliberately **not** dropped here:
//! dropping a column on SQLite/MySQL rewrites the table and makes rolling back
//! to v0.5.1 destructive. Production code stops reading and writing
//! `pull_requests.labels` and treats `pr_labels` as the sole owner.
//!
//! On `down`, the current normalized labels are written back into
//! `pull_requests.labels` before `pr_labels` is dropped. If any pull request's
//! serialized label array exceeds the legacy column's capacity, `down` stops
//! with an error before changing `pull_requests.labels` or dropping `pr_labels`.
//! A pull request whose labels are still the ones it was imported with keeps the
//! column as it is.
//!
//! # Resumability
//!
//! Every DDL step uses `create_table_if_absent` / `create_index_if_absent`, and
//! the backfill checks existing `labels` (using database equality) and
//! `pr_labels` rows before every insert. Stopping after any statement and
//! restarting is safe on SQLite, PostgreSQL, MySQL, and MariaDB.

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
        if manager.has_table("pr_labels").await?
            && manager.has_table("pull_requests").await?
            && manager.has_column("pull_requests", "labels").await?
        {
            restore_legacy_pr_labels(manager).await?;
        }
        manager
            .drop_table(Table::drop().table(PrLabels::Table).if_exists().to_owned())
            .await
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct LegacyColumnCapacity {
    max_chars: Option<usize>,
    max_bytes: Option<usize>,
}

fn parse_sqlite_declared_length(col_type: &str) -> Option<usize> {
    let start = col_type.find('(')?;
    let end = col_type[start + 1..].find(')')?;
    col_type[start + 1..start + 1 + end].trim().parse().ok()
}

async fn legacy_labels_column_capacity(
    db: &SchemaManagerConnection<'_>,
    backend: DbBackend,
) -> Result<LegacyColumnCapacity, DbErr> {
    match backend {
        DbBackend::MySql => {
            let row = db
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED) AS max_chars, \
                            CAST(CHARACTER_OCTET_LENGTH AS SIGNED) AS max_bytes \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() \
                       AND TABLE_NAME = 'pull_requests' \
                       AND COLUMN_NAME = 'labels'"
                        .to_string(),
                ))
                .await?;
            let Some(row) = row else {
                return Ok(LegacyColumnCapacity::default());
            };
            let max_chars = row
                .try_get::<Option<i64>>("", "max_chars")?
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0);
            let max_bytes = row
                .try_get::<Option<i64>>("", "max_bytes")?
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0);
            Ok(LegacyColumnCapacity {
                max_chars,
                max_bytes,
            })
        }
        DbBackend::Postgres => {
            let row = db
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT CAST(character_maximum_length AS BIGINT) AS max_chars, \
                            CAST(character_octet_length AS BIGINT) AS max_bytes \
                     FROM information_schema.columns \
                     WHERE table_schema = current_schema() \
                       AND table_name = 'pull_requests' \
                       AND column_name = 'labels'"
                        .to_string(),
                ))
                .await?;
            let Some(row) = row else {
                return Ok(LegacyColumnCapacity::default());
            };
            let max_chars = row
                .try_get::<Option<i64>>("", "max_chars")?
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0);
            let max_bytes = row
                .try_get::<Option<i64>>("", "max_bytes")?
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0);
            Ok(LegacyColumnCapacity {
                max_chars,
                max_bytes,
            })
        }
        DbBackend::Sqlite => {
            let rows = db
                .query_all_raw(Statement::from_string(
                    backend,
                    "PRAGMA table_info(pull_requests)".to_string(),
                ))
                .await?;
            for row in rows {
                let name: String = row.try_get("", "name")?;
                if name == "labels" {
                    let col_type: String = row.try_get("", "type")?;
                    return Ok(LegacyColumnCapacity {
                        max_chars: parse_sqlite_declared_length(&col_type),
                        max_bytes: None,
                    });
                }
            }
            Ok(LegacyColumnCapacity::default())
        }
        _ => unreachable!("no other database is supported"),
    }
}

async fn restore_legacy_pr_labels(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let backend = db.get_database_backend();
    let capacity = legacy_labels_column_capacity(db, backend).await?;

    let link_rows = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT pl.pr_id, l.name \
             FROM pr_labels pl \
             JOIN labels l ON l.id = pl.label_id \
             ORDER BY pl.pr_id ASC, pl.id ASC"
                .to_string(),
        ))
        .await?;
    let mut names_by_pr: HashMap<i64, Vec<String>> = HashMap::new();
    for row in link_rows {
        let pr_id: i64 = row.try_get("", "pr_id")?;
        let name: String = row.try_get("", "name")?;
        names_by_pr.entry(pr_id).or_default().push(name);
    }

    let pr_rows = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT id, labels FROM pull_requests ORDER BY id ASC".to_string(),
        ))
        .await?;

    // Validate every row before executing any write so an overflow stops the
    // rollback cleanly with both `pull_requests.labels` and `pr_labels` intact.
    let mut updates: Vec<(i64, Option<String>)> = Vec::new();
    for row in pr_rows {
        let pr_id: i64 = row.try_get("", "id")?;
        let current_legacy: Option<String> = row.try_get("", "labels")?;
        let current_names = match current_legacy.as_deref().map(legacy_label_names) {
            None => Some(Vec::new()),
            // What cannot be read is no label that is still there.
            Some(names) => names.ok(),
        };
        if current_names.as_ref() == Some(names_by_pr.get(&pr_id).unwrap_or(&Vec::new())) {
            continue;
        }
        let desired = match names_by_pr.get(&pr_id) {
            Some(names) if !names.is_empty() => {
                let json = serde_json::to_string(names).map_err(|error| {
                    DbErr::Custom(format!(
                        "cannot roll back m20261228_000075_pull_request_labels: \
                         failed to serialize labels for pull request {pr_id}: {error}"
                    ))
                })?;
                if let Some(limit) = capacity.max_chars {
                    let chars = json.chars().count();
                    if chars > limit {
                        return Err(DbErr::Custom(format!(
                            "cannot roll back m20261228_000075_pull_request_labels: \
                             pull request {pr_id} has labels JSON of {chars} characters, \
                             exceeding pull_requests.labels capacity of {limit} characters; \
                             pr_labels was left intact to prevent data loss"
                        )));
                    }
                }
                if let Some(limit) = capacity.max_bytes {
                    let bytes = json.len();
                    if bytes > limit {
                        return Err(DbErr::Custom(format!(
                            "cannot roll back m20261228_000075_pull_request_labels: \
                             pull request {pr_id} has labels JSON of {bytes} bytes, \
                             exceeding pull_requests.labels capacity of {limit} bytes; \
                             pr_labels was left intact to prevent data loss"
                        )));
                    }
                }
                Some(json)
            }
            _ => None,
        };
        if current_legacy != desired {
            updates.push((pr_id, desired));
        }
    }

    let update_sql = match backend {
        DbBackend::Postgres => "UPDATE pull_requests SET labels = $1 WHERE id = $2",
        _ => "UPDATE pull_requests SET labels = ? WHERE id = ?",
    };
    for (pr_id, desired) in updates {
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            update_sql,
            [desired.into(), pr_id.into()],
        ))
        .await?;
    }

    Ok(())
}

/// The labels in a value of `pull_requests.labels`, each once and in their order.
fn legacy_label_names(raw: &str) -> Result<Vec<String>, serde_json::Error> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = serde_json::from_str(raw.trim())?;
    let mut seen = HashSet::new();
    Ok(names
        .into_iter()
        .filter(|name| !name.trim().is_empty())
        .filter(|name| seen.insert(name.clone()))
        .collect())
}

fn truncate_label_name(name: &str) -> String {
    if name.chars().count() <= MAX_LABEL_NAME_CHARS {
        name.to_string()
    } else {
        name.chars().take(MAX_LABEL_NAME_CHARS).collect()
    }
}

fn disambiguated_label_name(original: &str, ordinal: usize) -> String {
    let suffix = format!("-{ordinal}");
    let keep = MAX_LABEL_NAME_CHARS.saturating_sub(suffix.chars().count());
    let mut out: String = original.chars().take(keep).collect();
    out.push_str(&suffix);
    out
}

struct LongLabelBackfill<'a> {
    db: &'a SchemaManagerConnection<'a>,
    backend: DbBackend,
    now: chrono::DateTime<Utc>,
    label_ids: &'a mut HashMap<(i64, String), i64>,
    existing: &'a HashSet<(i64, i64)>,
}

impl LongLabelBackfill<'_> {
    async fn resolve(
        &mut self,
        repo_id: i64,
        pr_id: i64,
        original_name: &str,
        exact_ids_for_pr: &HashSet<i64>,
        claimed_for_pr: &HashSet<i64>,
    ) -> Result<i64, DbErr> {
        let mut ordinal: usize = 1;
        loop {
            let candidate = if ordinal == 1 {
                truncate_label_name(original_name)
            } else {
                disambiguated_label_name(original_name, ordinal)
            };

            let occupied_id = if let Some(&id) = self.label_ids.get(&(repo_id, candidate.clone())) {
                Some(id)
            } else if let Some(id) =
                find_label_id_by_db_equality(self.db, self.backend, repo_id, &candidate).await?
            {
                self.label_ids.insert((repo_id, candidate.clone()), id);
                Some(id)
            } else {
                None
            };

            if let Some(existing_id) = occupied_id {
                // Re-running `up` over an already-migrated database must reuse the
                // disambiguated label previously linked to this PR instead of
                // creating `-N+1`, without ever collapsing onto a label that this
                // PR matched by exact name or already claimed for another name.
                if self.existing.contains(&(pr_id, existing_id))
                    && !exact_ids_for_pr.contains(&existing_id)
                    && !claimed_for_pr.contains(&existing_id)
                {
                    self.label_ids
                        .insert((repo_id, original_name.to_string()), existing_id);
                    return Ok(existing_id);
                }
                ordinal = ordinal.checked_add(1).ok_or_else(|| {
                    DbErr::Custom(format!(
                        "exhausted disambiguation suffixes for pull request {pr_id} label in repository {repo_id}"
                    ))
                })?;
                continue;
            }

            let id =
                insert_missing_label(self.db, self.backend, repo_id, &candidate, self.now).await?;
            if ordinal == 1 {
                tracing::warn!(
                    repo_id,
                    pr_id,
                    original_chars = original_name.chars().count(),
                    stored_name = %candidate,
                    "truncated missing pull request label name to fit 255-character limit"
                );
            } else {
                tracing::warn!(
                    repo_id,
                    pr_id,
                    original_chars = original_name.chars().count(),
                    stored_name = %candidate,
                    "truncated missing pull request label name collided with an existing label; created a disambiguated label"
                );
            }
            self.label_ids
                .insert((repo_id, original_name.to_string()), id);
            self.label_ids.insert((repo_id, candidate), id);
            return Ok(id);
        }
    }
}

async fn backfill_pr_labels(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let backend = db.get_database_backend();

    // Load all existing repository labels in Rust so `(repo_id, name)` lookup
    // is exact (case-sensitive) on every database backend.
    let label_rows = db
        .query_all_raw(Statement::from_string(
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
        .query_all_raw(Statement::from_string(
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
        .query_all_raw(Statement::from_string(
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
        let names = legacy_label_names(&raw).map_err(|error| {
            DbErr::Custom(format!(
                "cannot migrate pull_requests.labels: pull request {pr_id} contains invalid label JSON: {error}"
            ))
        })?;
        if !names.is_empty() {
            parsed.push((pr_id, repo_id, names));
        }
    }

    let now = Utc::now();
    for (pr_id, repo_id, names) in parsed {
        // First pass: resolve every name that already exists in `labels` by
        // its full original name (exact cache or database-equality lookup).
        // Never truncate before searching so distinct long names on SQLite
        // keep their exact label IDs across initial import and down -> up.
        //
        // Each id goes to the place its name has: the order of the links is the
        // order the labels are shown in.
        let mut resolved_ids: Vec<Option<i64>> = vec![None; names.len()];
        let mut exact_ids_for_pr: HashSet<i64> = HashSet::new();
        let mut missing_names: Vec<(usize, String)> = Vec::new();
        for (place, name) in names.into_iter().enumerate() {
            if let Some(&id) = label_ids.get(&(repo_id, name.clone())) {
                exact_ids_for_pr.insert(id);
                resolved_ids[place] = Some(id);
            } else if let Some(id) =
                find_label_id_by_db_equality(db, backend, repo_id, &name).await?
            {
                // The database's own collation considers this full name equal
                // to an existing label in the same repository (e.g. `Bug` vs
                // `bug` on MySQL/MariaDB). Reuse that row instead of tripping
                // the unique constraint.
                label_ids.insert((repo_id, name), id);
                exact_ids_for_pr.insert(id);
                resolved_ids[place] = Some(id);
            } else {
                missing_names.push((place, name));
            }
        }

        // Second pass: create missing labels, enforcing the 255-character
        // limit only here and disambiguating any truncation collision instead
        // of silently merging distinct names.
        let mut claimed_for_pr = exact_ids_for_pr.clone();
        for (place, name) in missing_names {
            let label_id = if let Some(&id) = label_ids.get(&(repo_id, name.clone())) {
                id
            } else if name.chars().count() <= MAX_LABEL_NAME_CHARS {
                if let Some(id) = find_label_id_by_db_equality(db, backend, repo_id, &name).await? {
                    label_ids.insert((repo_id, name), id);
                    id
                } else {
                    let id = insert_missing_label(db, backend, repo_id, &name, now).await?;
                    label_ids.insert((repo_id, name), id);
                    id
                }
            } else {
                LongLabelBackfill {
                    db,
                    backend,
                    now,
                    label_ids: &mut label_ids,
                    existing: &existing,
                }
                .resolve(repo_id, pr_id, &name, &exact_ids_for_pr, &claimed_for_pr)
                .await?
            };
            claimed_for_pr.insert(label_id);
            resolved_ids[place] = Some(label_id);
        }

        for label_id in resolved_ids.into_iter().flatten() {
            if existing.insert((pr_id, label_id)) {
                db.execute_raw(Statement::from_sql_and_values(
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

async fn find_label_id_by_db_equality(
    db: &SchemaManagerConnection<'_>,
    backend: DbBackend,
    repo_id: i64,
    name: &str,
) -> Result<Option<i64>, DbErr> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            match backend {
                DbBackend::Postgres => {
                    "SELECT id FROM labels WHERE repo_id = $1 AND name = $2 ORDER BY id ASC LIMIT 1"
                }
                _ => "SELECT id FROM labels WHERE repo_id = ? AND name = ? ORDER BY id ASC LIMIT 1",
            },
            [repo_id.into(), name.into()],
        ))
        .await?;
    row.map(|row| row.try_get("", "id")).transpose()
}

async fn insert_missing_label(
    db: &SchemaManagerConnection<'_>,
    backend: DbBackend,
    repo_id: i64,
    name: &str,
    now: chrono::DateTime<Utc>,
) -> Result<i64, DbErr> {
    db.execute_raw(Statement::from_sql_and_values(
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

    find_label_id_by_db_equality(db, backend, repo_id, name)
        .await?
        .ok_or_else(|| {
            DbErr::Custom(format!(
                "inserted missing label {name:?} in repository {repo_id}, but could not read its id"
            ))
        })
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

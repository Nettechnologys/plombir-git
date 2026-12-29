//! Database operations for the `pr_labels` junction table.

use anyhow::{Context, Result};
use sea_orm::{ConnectionTrait, *};
use std::collections::HashMap;

use crate::entities::pr_label::{self, ActiveModel, Entity as PrLabelEntity};

/// Set labels for a pull request (replace all existing labels).
///
/// Generic over the connection so the junction write joins the pull request's
/// own transaction instead of committing separately. Passing a
/// `DatabaseTransaction` nests a savepoint so the delete+insert pair rolls back
/// with the outer transaction on failure.
pub async fn set_labels<C>(db: &C, pr_id: i64, label_ids: Vec<i64>) -> Result<()>
where
    C: ConnectionTrait + TransactionTrait,
{
    let txn = db.begin().await.context("db: begin transaction")?;

    PrLabelEntity::delete_many()
        .filter(pr_label::Column::PrId.eq(pr_id))
        .exec(&txn)
        .await
        .context("db: delete existing PR labels")?;

    let mut seen = std::collections::HashSet::new();
    for label_id in label_ids.into_iter().filter(|id| seen.insert(*id)) {
        let model = ActiveModel {
            pr_id: Set(pr_id),
            label_id: Set(label_id),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };
        model.insert(&txn).await.context("db: insert PR label")?;
    }

    txn.commit().await.context("db: commit transaction")?;
    Ok(())
}

/// Get all label IDs for a pull request.
pub async fn get_label_ids<C>(db: &C, pr_id: i64) -> Result<Vec<i64>>
where
    C: ConnectionTrait,
{
    let labels = PrLabelEntity::find()
        .filter(pr_label::Column::PrId.eq(pr_id))
        .order_by_asc(pr_label::Column::Id)
        .all(db)
        .await
        .context("db: get PR label ids")?;
    Ok(labels.into_iter().map(|l| l.label_id).collect())
}

/// Read the current committed label IDs for a pull request under an exclusive
/// lock (`SELECT … FOR UPDATE` on PostgreSQL/MySQL/MariaDB).
///
/// Under InnoDB `REPEATABLE READ`, a plain `SELECT` reads from the snapshot
/// established at the transaction's first plain read — which can precede
/// acquiring the pull request row lock if an earlier check (permission or
/// milestone hold) ran first. Locking the `pr_labels` rows by the indexed
/// `pr_id` leading key forces a current read after the PR row is held.
pub async fn get_label_ids_for_update(txn: &DatabaseTransaction, pr_id: i64) -> Result<Vec<i64>> {
    let labels = PrLabelEntity::find()
        .filter(pr_label::Column::PrId.eq(pr_id))
        .order_by_asc(pr_label::Column::Id)
        .lock_exclusive()
        .all(txn)
        .await
        .context("db: lock PR label ids")?;
    Ok(labels.into_iter().map(|l| l.label_id).collect())
}

/// Load the canonical label names for a batch of pull requests.
///
/// Names come from `labels` through `pr_labels`; the retired
/// `pull_requests.labels` column is never consulted. Ordering follows junction
/// insertion order, preserving the order a request supplied.
pub async fn get_label_names_by_pr_ids(
    db: &DatabaseConnection,
    pr_ids: &[i64],
) -> Result<HashMap<i64, Vec<String>>> {
    if pr_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let ids = pr_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let backend = db.get_database_backend();
    let rows = db
        .query_all(Statement::from_string(
            backend,
            format!(
                "SELECT pl.pr_id, l.name FROM pr_labels pl \
                 JOIN labels l ON l.id = pl.label_id \
                 WHERE pl.pr_id IN ({ids}) ORDER BY pl.id"
            ),
        ))
        .await
        .context("db: get PR label names")?;

    let mut names = HashMap::new();
    for row in rows {
        let pr_id: i64 = row
            .try_get("", "pr_id")
            .context("db: decode pr id for label name")?;
        let name: String = row
            .try_get("", "name")
            .context("db: decode PR label name")?;
        names.entry(pr_id).or_insert_with(Vec::new).push(name);
    }
    Ok(names)
}

/// Delete all pull request label links for a label ID (used when deleting a label).
pub async fn delete_by_label_id<C>(db: &C, label_id: i64) -> Result<()>
where
    C: ConnectionTrait,
{
    PrLabelEntity::delete_many()
        .filter(pr_label::Column::LabelId.eq(label_id))
        .exec(db)
        .await
        .context("db: delete PR labels by label id")?;
    Ok(())
}

/// Find pull request IDs that have ALL of the specified labels within one repo,
/// optionally narrowed by `state` and `milestone_id`. Returns `(page_ids, total)`.
pub async fn find_prs_with_all_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    label_ids: &[i64],
    state: Option<&str>,
    milestone_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<i64>, i64)> {
    if label_ids.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let label_list = label_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let state_clause = if state.is_some() {
        " AND pr.state = ?"
    } else {
        ""
    };
    let milestone_clause = if milestone_id.is_some() {
        " AND pr.milestone_id = ?"
    } else {
        ""
    };
    let mut values: Vec<Value> = vec![repo_id.into()];
    if let Some(s) = state {
        values.push(s.into());
    }
    if let Some(milestone_id) = milestone_id {
        values.push(milestone_id.into());
    }
    let matching_sql = format!(
        "SELECT pl.pr_id FROM pr_labels pl \
         JOIN pull_requests pr ON pr.id = pl.pr_id \
         WHERE pl.label_id IN ({label_list}) AND pr.repo_id = ?{state_clause}{milestone_clause} \
         GROUP BY pl.pr_id HAVING COUNT(DISTINCT pl.label_id) = {}",
        label_ids.len()
    );

    let count_sql = format!("SELECT COUNT(*) FROM ({matching_sql}) AS matched");
    let backend = db.get_database_backend();
    let total = db
        .query_one(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(backend, &count_sql),
            values.clone(),
        ))
        .await
        .context("db: count PRs with all labels")?;
    let total = decode_total(total)?;

    let sql = format!("{matching_sql} ORDER BY pl.pr_id DESC LIMIT {limit} OFFSET {offset}");
    let rows = db
        .query_all(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(backend, &sql),
            values,
        ))
        .await
        .context("db: find PRs with all labels")?;

    let pr_ids = rows
        .iter()
        .map(|row| row.try_get_by_index(0))
        .collect::<Result<Vec<i64>, DbErr>>()
        .context("db: find PRs with all labels: decode pr_id")?;

    Ok((pr_ids, total))
}

fn decode_total(row: Option<QueryResult>) -> Result<i64> {
    let row = row.context("db: count PRs with all labels: aggregate returned no row")?;
    row.try_get_by_index(0)
        .context("db: count PRs with all labels: decode total")
}

//! Label service — business logic for label CRUD.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait,
};

use rg_db::entities::label::{ActiveModel as LabelActiveModel, Model as Label};
use rg_db::ops::{issue_label_ops, label_ops, pr_label_ops};

/// List all labels for a repository.
pub async fn list_labels(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<Label>> {
    label_ops::list_by_repo(db, repo_id).await
}

/// Get a single label by ID.
///
/// Both "no such label" outcomes carry [`crate::error::NotFound`], so the HTTP
/// layer can answer `404` to them *without* having to answer `404` to a failed
/// query as well. The mismatched-repo branch stays a plain "label not found" on
/// purpose: telling the caller that label #7 exists but belongs to someone
/// else's repository is a leak.
pub async fn get_label(db: &DatabaseConnection, repo_id: i64, label_id: i64) -> Result<Label> {
    let label = label_ops::find_by_id(db, label_id)
        .await?
        .ok_or_else(|| crate::error::not_found("label"))?;
    if label.repo_id != repo_id {
        return Err(crate::error::not_found("label"));
    }
    Ok(label)
}

/// A label's name and description are one-line fields, `VARCHAR(255)` on MySQL.
fn check_label_lengths(name: Option<&str>, description: Option<&str>) -> Result<()> {
    use crate::text_limits::{check_optional, MAX_LINE_CHARS};
    check_optional("name", name, MAX_LINE_CHARS)?;
    check_optional("description", description, MAX_LINE_CHARS)
}

/// Create a new label.
pub async fn create_label(
    db: &DatabaseConnection,
    repo_id: i64,
    name: String,
    color: String,
    description: Option<String>,
) -> Result<Label> {
    if name.trim().is_empty() {
        return Err(crate::error::invalid_request("label name cannot be empty"));
    }
    check_label_lengths(Some(&name), description.as_deref())?;
    // `#` plus seven characters was not the rule: `#0;x:1;` passed it and the
    // web client writes the stored colour into a `style` attribute under a CSP
    // that allows inline styles. The shared validator closes the declaration
    // and normalises the case — see [`crate::validate_hex_color`].
    let color = crate::validate_hex_color(&color)?;

    let now = Utc::now();
    let model = LabelActiveModel {
        repo_id: Set(repo_id),
        name: Set(name.clone()),
        color: Set(color),
        description: Set(description),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    // `idx_labels_repo_name_unique` refuses a repeated name, and there is no
    // read before this insert to notice it first — so unlike the create paths
    // that carry a pre-check, this is not a race that only a loser hits. Every
    // caller who reuses a label name lands here, and the unclassified `DbErr`
    // left as a `500`: the API said the server had broken for the single most
    // ordinary mistake a labels UI can make.
    //
    // Classified rather than pre-read: a pre-check would add a second statement
    // whose answer this one already has, and the sequential and concurrent
    // cases would then need two different messages for one outcome.
    label_ops::create(db, model).await.map_err(|error| {
        if rg_db::is_unique_violation_anyhow(&error) {
            label_already_exists(&name)
        } else {
            error
        }
    })
}

/// The answer to a name this repository has already used.
///
/// `Conflict`, not `InvalidRequest`: the name is well-formed and the request is
/// correct — an existing row refuses it, and only deleting or renaming that row
/// changes the answer. Same reading as `mirror already exists for this
/// repository` and the taken-username branch of registration.
///
/// The name is echoed because the caller just sent it; nothing else from the
/// database reaches the client, so no constraint or `db:` text leaks (H-05).
fn label_already_exists(name: &str) -> anyhow::Error {
    crate::error::conflict(format!("label '{name}' already exists in this repository"))
}

/// Update an existing label.
///
/// Takes `owner`/`repo_name` rather than the label id alone: the HTTP layer
/// checks write access against a repository, so the label it then mutates has to
/// be the one that lives in it. With a bare id the two halves referred to
/// different rows, and write access to any one repository was enough to rename a
/// label in every other. Scoping in the signature makes that unbypassable —
/// there is no way left to call this without naming the repository.
pub async fn update_label(
    db: &DatabaseConnection,
    repo_id: i64,
    label_id: i64,
    name: Option<String>,
    color: Option<String>,
    description: Option<Option<String>>,
) -> Result<Label> {
    check_label_lengths(
        name.as_deref(),
        description.as_ref().and_then(Option::as_deref),
    )?;
    update_label_after_read(db, repo_id, label_id, name, color, description, || {
        std::future::ready(Ok(()))
    })
    .await
}

/// Testable boundary between the scoped read and the conditional write.
async fn update_label_after_read<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    label_id: i64,
    mut name: Option<String>,
    color: Option<String>,
    description: Option<Option<String>>,
    after_read: F,
) -> Result<Label>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let label = label_ops::find_by_id(db, label_id)
        .await?
        .ok_or_else(|| crate::error::not_found("label"))?;
    // Same reasoning as `get_label`: a label belonging to another repository is
    // reported as absent, not forbidden, so the route cannot be used to probe
    // which label ids exist.
    if label.repo_id != repo_id {
        return Err(crate::error::not_found("label"));
    }

    // Typed rather than `bail!`: the HTTP layer answers `400` only to
    // `InvalidRequest`, so a plain `anyhow!` here would arrive as a 500 and a
    // failed query would arrive as a 400.
    // Kept for the classification below: the message needs the name the caller
    // sent even after the option has moved into the database operation.
    let mut renamed_to = None;
    if let Some(n) = name.as_ref() {
        if n.trim().is_empty() {
            return Err(crate::error::invalid_request("label name cannot be empty"));
        }
        renamed_to = Some(n.clone());
    }
    // One rule for create and update alike; see [`crate::validate_hex_color`].
    let color = color
        .map(|value| crate::validate_hex_color(&value))
        .transpose()?;

    after_read().await?;

    // A rename onto a name the repository already uses hits the same unique
    // index as `create_label`, one route over. Renaming `bug` to `enhancement`
    // is the same ordinary mistake as creating a second `enhancement`, and it
    // was answered the same wrong way — an unclassified 500.
    let updated = label_ops::update(db, label.id, name.take(), color, description, Utc::now())
        .await
        .map_err(|error| match renamed_to {
            Some(name) if rg_db::is_unique_violation_anyhow(&error) => label_already_exists(&name),
            // A write that failed for any other reason — or one that never
            // touched the name — stays an error. Reporting an outage as the
            // caller's duplicate is the misattribution this whole class costs.
            _ => error,
        })?;
    updated.ok_or_else(|| crate::error::not_found("label"))
}

/// Delete a label and all of its issue/PR links in a single transaction.
///
/// Locks the repository before the label row, matching the lock order of pull
/// request label writes (`repository → … → labels → pr_labels`). Performing
/// the cleanup and parent delete inside one transaction ensures that a failure
/// deleting the `labels` row (for example from a database trigger) rolls back
/// the `issue_labels` and `pr_labels` deletes instead of leaving the label
/// stripped from every issue and pull request.
pub async fn delete_label(db: &DatabaseConnection, repo_id: i64, label_id: i64) -> Result<()> {
    rg_db::contention::retry_transaction("delete label", || async {
        let txn = db.begin().await.context("db: begin label delete")?;
        let deleted: Result<bool> = async {
            rg_db::ops::administration_ops::lock_repository(&txn, repo_id).await?;
            let Some(label) = label_ops::lock_by_id_for_update(&txn, label_id).await? else {
                return Ok(false);
            };
            if label.repo_id != repo_id {
                return Ok(false);
            }
            issue_label_ops::delete_by_label_id(&txn, label_id).await?;
            pr_label_ops::delete_by_label_id(&txn, label_id).await?;
            label_ops::delete_by_id_in_repo(&txn, repo_id, label_id).await
        }
        .await;
        match deleted {
            Ok(true) => {
                txn.commit().await.context("db: commit label delete")?;
                Ok(())
            }
            Ok(false) => {
                txn.rollback().await.context("db: roll back label delete")?;
                Err(crate::error::not_found("label"))
            }
            Err(error) => {
                if let Err(rollback_error) = txn.rollback().await {
                    return Err(error).context(format!(
                        "label delete failed and its transaction could not be rolled back: \
                         {rollback_error}"
                    ));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Get labels for an issue (batch query — avoids N+1).
pub async fn get_issue_labels(db: &DatabaseConnection, issue_id: i64) -> Result<Vec<Label>> {
    let label_ids = issue_label_ops::get_label_ids(db, issue_id).await?;
    label_ops::find_by_ids(db, &label_ids).await
}

/// Resolve label names to the ids of this repository's labels.
///
/// One helper for every path that turns names into ids — reading and writing
/// alike. The three copies of `filter(|l| names.contains(&l.name))` that
/// preceded it disagreed on what an unknown name meant: the filter on the read
/// path narrowed a search, the two on the write path dropped the label and
/// still answered `201`/`200` listing it. A name the repository does not have
/// is refused here, once, with the name in the message.
///
/// Repeats collapse: `["bug", "bug"]` is one label, not a condition that can
/// never match and not a duplicate insert.
pub async fn resolve_label_ids(
    db: &DatabaseConnection,
    repo_id: i64,
    names: &[String],
) -> Result<Vec<i64>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }

    // A failed read is not "the repository has no such label": answering
    // `invalid_request` to a dead connection would blame the caller for our
    // outage, so the query's own error propagates.
    let all_labels = label_ops::list_by_repo(db, repo_id).await?;

    let mut ids: Vec<i64> = Vec::with_capacity(names.len());
    for name in names {
        let Some(label) = all_labels.iter().find(|l| &l.name == name) else {
            return Err(crate::error::invalid_request(format!(
                "unknown label: {}",
                name.chars().take(64).collect::<String>()
            )));
        };
        if !ids.contains(&label.id) {
            ids.push(label.id);
        }
    }
    Ok(ids)
}

/// Resolve label names to the ids of this repository's labels, answering
/// `NotFound` (`404`) when any name is absent or belongs to another repository.
///
/// Generic over [`ConnectionTrait`] so pull-request writes can resolve both
/// ahead of git ref work and again inside their write transaction. Repeats
/// collapse while preserving first-seen order.
pub async fn resolve_label_ids_not_found<C>(
    db: &C,
    repo_id: i64,
    names: &[String],
) -> Result<Vec<i64>>
where
    C: ConnectionTrait,
{
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let all_labels = label_ops::list_by_repo(db, repo_id).await?;

    let mut ids: Vec<i64> = Vec::with_capacity(names.len());
    for name in names {
        let Some(label) = all_labels.iter().find(|l| &l.name == name) else {
            return Err(crate::error::not_found("label"));
        };
        if !ids.contains(&label.id) {
            ids.push(label.id);
        }
    }
    Ok(ids)
}

/// Resolve label names to the ids of this repository's labels inside `txn`,
/// locking every selected label row exclusively in ascending `id` order until
/// `txn` ends, and verifying each row's current `repo_id` and exact `name`
/// under the lock.
///
/// Answers `NotFound` (`404`) when any requested name is absent, belongs to
/// another repository, or was deleted/renamed before its lock was acquired.
/// Holding the label rows prevents a concurrent delete from triggering a
/// foreign-key violation (`500`) on `pr_labels` insertion.
pub async fn resolve_and_lock_label_ids_not_found(
    txn: &DatabaseTransaction,
    repo_id: i64,
    names: &[String],
) -> Result<Vec<i64>> {
    resolve_and_lock_label_ids_not_found_gated(txn, repo_id, names, |_| std::future::ready(()))
        .await
}

/// Same locked ascending-`id` resolution as
/// [`resolve_and_lock_label_ids_not_found`], answering `InvalidRequest` (`400`)
/// when any requested name is absent or changed concurrently — matching the
/// issue endpoints' `resolve_label_ids` contract.
pub(crate) async fn resolve_and_lock_label_ids(
    txn: &DatabaseTransaction,
    repo_id: i64,
    names: &[String],
) -> Result<Vec<i64>> {
    resolve_and_lock_label_ids_inner(
        txn,
        repo_id,
        names,
        |_| std::future::ready(()),
        Some(|name: &str| {
            crate::error::invalid_request(format!(
                "unknown label: {}",
                name.chars().take(64).collect::<String>()
            ))
        }),
    )
    .await
}

/// Locked ascending-`id` resolution for issue-template labels: skips any name
/// that no longer exists (or was renamed/deleted concurrently) instead of
/// failing the reporter's issue creation, while still holding the remaining
/// label rows until `txn` commits.
pub(crate) async fn resolve_and_lock_known_label_ids(
    txn: &DatabaseTransaction,
    repo_id: i64,
    names: &[String],
) -> Result<Vec<i64>> {
    resolve_and_lock_label_ids_inner(
        txn,
        repo_id,
        names,
        |_| std::future::ready(()),
        None::<fn(&str) -> anyhow::Error>,
    )
    .await
}

/// Testable seam between candidate lookup and ascending-id row locking in
/// [`resolve_and_lock_label_ids_not_found`].
pub(crate) async fn resolve_and_lock_label_ids_not_found_gated<'a, F, Fut>(
    txn: &'a DatabaseTransaction,
    repo_id: i64,
    names: &[String],
    after_candidate_read: F,
) -> Result<Vec<i64>>
where
    F: FnOnce(&'a DatabaseTransaction) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    resolve_and_lock_label_ids_inner(
        txn,
        repo_id,
        names,
        after_candidate_read,
        Some(|_name: &str| crate::error::not_found("label")),
    )
    .await
}

async fn resolve_and_lock_label_ids_inner<'a, F, Fut, M>(
    txn: &'a DatabaseTransaction,
    repo_id: i64,
    names: &[String],
    after_candidate_read: F,
    missing_error: Option<M>,
) -> Result<Vec<i64>>
where
    F: FnOnce(&'a DatabaseTransaction) -> Fut,
    Fut: std::future::Future<Output = ()>,
    M: Fn(&str) -> anyhow::Error,
{
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let all_labels = label_ops::list_by_repo(txn, repo_id).await?;
    let mut requested: Vec<(i64, &str)> = Vec::with_capacity(names.len());
    let mut seen_ids: Vec<i64> = Vec::with_capacity(names.len());
    for name in names {
        let Some(label) = all_labels.iter().find(|l| &l.name == name) else {
            if let Some(ref make_err) = missing_error {
                return Err(make_err(name));
            }
            continue;
        };
        if !seen_ids.contains(&label.id) {
            seen_ids.push(label.id);
            requested.push((label.id, name.as_str()));
        }
    }

    after_candidate_read(txn).await;

    // Lock label rows strictly in ascending primary-key order to prevent
    // deadlocks when two transactions request overlapping sets in opposite
    // orders.
    let mut lock_order = seen_ids;
    lock_order.sort_unstable();
    let mut locked: HashMap<i64, Label> = HashMap::with_capacity(lock_order.len());
    for id in lock_order {
        let Some(row) = label_ops::lock_by_id_for_update(txn, id).await? else {
            if let Some(ref make_err) = missing_error {
                let name = requested
                    .iter()
                    .find(|(req_id, _)| *req_id == id)
                    .map_or("", |(_, name)| *name);
                return Err(make_err(name));
            }
            continue;
        };
        if row.repo_id != repo_id {
            if let Some(ref make_err) = missing_error {
                let name = requested
                    .iter()
                    .find(|(req_id, _)| *req_id == id)
                    .map_or("", |(_, name)| *name);
                return Err(make_err(name));
            }
            continue;
        }
        locked.insert(id, row);
    }

    // Re-verify exact name and repository under the locks, returning IDs in
    // the caller's first-seen order.
    let mut ordered_ids = Vec::with_capacity(requested.len());
    for (id, expected_name) in requested {
        let Some(row) = locked.get(&id) else {
            if let Some(ref make_err) = missing_error {
                return Err(make_err(expected_name));
            }
            continue;
        };
        if row.repo_id != repo_id || row.name != expected_name {
            if let Some(ref make_err) = missing_error {
                return Err(make_err(expected_name));
            }
            continue;
        }
        ordered_ids.push(id);
    }
    Ok(ordered_ids)
}

/// Those of `names` that are labels of this repository, each once.
///
/// For names nobody typed into the request — an issue template's. The template
/// is a file that outlives a label being renamed or deleted, and whoever files
/// the issue can correct neither, so an unknown name is passed over where
/// [`resolve_label_ids`] refuses it.
pub async fn known_label_names(
    db: &DatabaseConnection,
    repo_id: i64,
    names: Vec<String>,
) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let labels = label_ops::list_by_repo(db, repo_id).await?;
    let mut known: Vec<String> = Vec::new();
    for name in names {
        if labels.iter().any(|label| label.name == name) && !known.contains(&name) {
            known.push(name);
        }
    }
    Ok(known)
}

#[cfg(test)]
mod update_delete_tests {
    use super::*;
    use rg_db::entities::repository;
    use sea_orm::{NotSet, Set};

    async fn fixture() -> (tempfile::TempDir, DatabaseConnection, i64, i64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "label-race-owner",
            "label-race-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("label-race-repo".to_string()),
                description: Set(None),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .expect("create repository");
        let label = label_ops::create(
            &db,
            LabelActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                name: Set("bug".to_string()),
                color: Set("#ff0000".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create label");

        (dir, db, repo.id, label.id)
    }

    #[tokio::test]
    async fn delete_after_the_scoped_read_is_typed_not_found() {
        let (_dir, db, repo_id, label_id) = fixture().await;

        let error = update_label_after_read(
            &db,
            repo_id,
            label_id,
            Some("fixed".to_string()),
            Some("#00ff00".to_string()),
            None,
            || async {
                assert!(label_ops::delete_by_id_in_repo(&db, repo_id, label_id)
                    .await
                    .expect("the competing label delete succeeds"));
                Ok(())
            },
        )
        .await
        .expect_err("a winning delete must not become a successful label update");

        let typed = error
            .downcast_ref::<crate::error::NotFound>()
            .expect("the lost race must stay classifiable as HTTP 404");
        assert_eq!(typed.resource, "label");
    }

    #[tokio::test]
    async fn delete_label_rolls_back_issue_and_pr_links_when_parent_delete_fails() {
        use rg_db::entities::{issue, pull_request};
        use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _};

        let (_dir, db, repo_id, label_id) = fixture().await;
        let owner = rg_db::ops::user_ops::find_by_username(&db, "label-race-owner")
            .await
            .unwrap()
            .unwrap();
        let now = Utc::now();

        let issue = issue::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(1),
            title: Set("Labeled issue".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            author_id: Set(owner.id),
            assignee_id: Set(None),
            milestone_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            closed_at: Set(None),
            deleted_at: Set(None),
            original_author: Set(None),
            original_author_id: Set(None),
            original_service: Set(None),
            closed_by_pull_id: NotSet,
        }
        .insert(&db)
        .await
        .expect("create issue");
        let pr = rg_db::ops::pull_request_ops::create(
            &db,
            pull_request::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                number: Set(1),
                title: Set("Labeled PR".to_string()),
                body: Set(None),
                state: Set("open".to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(owner.id),
                reviewer_id: NotSet,
                head_branch: Set("feat".to_string()),
                base_branch: Set("main".to_string()),
                head_sha: Set(None),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                head_is_external: Set(false),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(None),
                labels: NotSet,
                created_at: Set(now),
                updated_at: Set(now),
                closed_at: Set(None),
                merged_at: Set(None),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
                closing_issues: NotSet,
            },
        )
        .await
        .expect("create PR");

        issue_label_ops::set_labels(&db, issue.id, vec![label_id])
            .await
            .expect("attach label to issue");
        pr_label_ops::set_labels(&db, pr.id, vec![label_id])
            .await
            .expect("attach label to PR");

        // Block only DELETE on `labels`: if `delete_label` cleaned up junction
        // rows outside the parent delete's transaction, both links would vanish
        // while the label remained in the catalog.
        db.execute_unprepared(
            "CREATE TRIGGER block_label_delete BEFORE DELETE ON labels \
             BEGIN SELECT RAISE(ABORT, 'delete blocked by test trigger'); END;",
        )
        .await
        .expect("create trigger");

        let err = delete_label(&db, repo_id, label_id)
            .await
            .expect_err("delete_label must propagate parent delete failure");
        assert!(
            err.downcast_ref::<crate::error::NotFound>().is_none(),
            "trigger failure must stay a DB error, not 404: {err:#}"
        );

        assert!(
            label_ops::find_by_id(&db, label_id)
                .await
                .unwrap()
                .is_some(),
            "label must remain in catalog"
        );
        assert_eq!(
            issue_label_ops::get_label_ids(&db, issue.id).await.unwrap(),
            vec![label_id],
            "issue_labels must roll back when parent delete fails"
        );
        assert_eq!(
            pr_label_ops::get_label_names_by_pr_ids(&db, &[pr.id])
                .await
                .unwrap()
                .remove(&pr.id)
                .unwrap_or_default(),
            vec!["bug".to_string()],
            "pr_labels must roll back when parent delete fails"
        );
    }

    #[tokio::test]
    async fn resolve_and_lock_label_ids_refuses_renamed_or_deleted_label_as_not_found() {
        let (_dir, db, repo_id, label_id) = fixture().await;
        let now = Utc::now();
        let second = label_ops::create(
            &db,
            LabelActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                name: Set("docs".to_string()),
                color: Set("#0075ca".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create second label");

        // Request in reverse id order: returns IDs in requested order while
        // locking rows in ascending id order.
        let txn = db.begin().await.unwrap();
        let ids = resolve_and_lock_label_ids_not_found(
            &txn,
            repo_id,
            &["docs".to_string(), "bug".to_string()],
        )
        .await
        .expect("resolve and lock both labels");
        txn.commit().await.unwrap();
        assert_eq!(ids, vec![second.id, label_id]);

        // If a label is renamed or deleted between candidate read and lock
        // verification, `NotFound("label")` (404) is returned.
        let txn = db.begin().await.unwrap();
        let err = resolve_and_lock_label_ids_not_found_gated(
            &txn,
            repo_id,
            &["bug".to_string()],
            |tx| async move {
                tx.execute_unprepared(&format!(
                    "UPDATE labels SET name = 'renamed-bug' WHERE id = {label_id}"
                ))
                .await
                .expect("rename label before lock verification");
            },
        )
        .await
        .expect_err("renamed label must fail under lock verification");
        txn.rollback().await.unwrap();
        assert!(
            err.downcast_ref::<crate::error::NotFound>().is_some(),
            "expected NotFound (404) on rename, got {err:#}"
        );

        let txn = db.begin().await.unwrap();
        let err = resolve_and_lock_label_ids_not_found_gated(
            &txn,
            repo_id,
            &["bug".to_string()],
            |tx| async move {
                assert!(label_ops::delete_by_id_in_repo(tx, repo_id, label_id)
                    .await
                    .expect("delete label before lock verification"));
            },
        )
        .await
        .expect_err("deleted label must fail under lock verification");
        txn.rollback().await.unwrap();
        assert!(
            err.downcast_ref::<crate::error::NotFound>().is_some(),
            "expected NotFound (404) on delete, got {err:#}"
        );
    }
}

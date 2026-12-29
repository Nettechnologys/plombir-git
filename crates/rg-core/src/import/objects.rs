//! Writing what an import brings: every issue, pull request and release whole
//! or not at all, with a record of where it came from (card_e0da85bcaa76,
//! card_ec3b6261d072).
//!
//! An object and what was written on it arrive in several answers of the
//! source, and an import can stop between any two of them. So everything on an
//! object is fetched first and written in one transaction, together with the
//! `imported_objects` row that says which object of which repository it is. An
//! import started again goes by that row alone: it leaves out what the row
//! calls complete, and an object without one is not an earlier import's work,
//! whatever its number and date.
//!
//! One refused row takes the whole object back. The import names it and goes
//! on, and the next one tries it again.
//!
//! The files of a release are the exception: they are downloaded one by one
//! after it is written, and its record is complete once all of them are here.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sea_orm::{
    ActiveModelTrait, ActiveValue, DatabaseConnection, DatabaseTransaction, Set, TransactionTrait,
};

use rg_db::contention::ContentionBudget;
use rg_db::entities::{
    imported_object, issue, issue_comment, pr_review, pull_request, release, review_comment,
};
use rg_db::ops::imported_assignment_ops::{self, AssignedObject, SourcePerson};
use rg_db::ops::imported_object_ops::{self, ObjectKind, SourceRepository};
use rg_db::ops::{
    administration_ops, issue_label_ops, milestone_ops, pr_label_ops, pr_review_ops,
    review_comment_ops,
};

use super::service::OriginalAuthor;
use crate::db_retry::{classify_anyhow, Retry};

/// Something written on an object was refused, and the object was taken back
/// with it. Marks an error as not being about the object's own row.
#[derive(Debug, thiserror::Error)]
#[error("a part of the imported object could not be saved")]
pub(super) struct PartRefused;

/// What earlier imports from one repository brought, by what the source calls
/// it.
pub(super) struct Brought(HashMap<String, imported_object::Model>);

impl Brought {
    pub(super) async fn read(
        db: &DatabaseConnection,
        source: &SourceRepository<'_>,
        kind: ObjectKind,
    ) -> Result<Self> {
        Ok(Self(
            imported_object_ops::brought(db, source, kind)
                .await?
                .into_iter()
                .map(|record| (record.source_id.clone(), record))
                .collect(),
        ))
    }

    pub(super) fn get(&self, source_id: &str) -> Option<&imported_object::Model> {
        self.0.get(source_id)
    }
}

/// The people the source had on an object, with the role they had there.
pub(super) type People = Vec<(&'static str, Vec<OriginalAuthor>)>;

pub(super) struct NewIssue {
    pub(super) number: i64,
    pub(super) row: issue::ActiveModel,
    pub(super) label_ids: Vec<i64>,
    pub(super) people: People,
    /// `issue_id` is filled in as they are written.
    pub(super) comments: Vec<issue_comment::ActiveModel>,
}

pub(super) struct NewPullRequest {
    pub(super) number: i64,
    pub(super) row: pull_request::ActiveModel,
    pub(super) label_ids: Vec<i64>,
    pub(super) people: People,
    /// The conversation, the verdicts, and the reviews that only carry comments
    /// on lines, in the order they are to be shown. `pr_id` is filled in as
    /// they are written.
    pub(super) reviews: Vec<pr_review::ActiveModel>,
    pub(super) line_comments: Vec<NewLineComment>,
    /// Nothing the source has on it had to be left out.
    pub(super) complete: bool,
}

pub(super) struct NewLineComment {
    /// Which of [`NewPullRequest::reviews`] it belongs to.
    pub(super) review: usize,
    /// Which of the line comments before it this one answers.
    pub(super) reply_to: Option<usize>,
    /// `pr_id`, `review_id` and `reply_to_id` are filled in as it is written.
    pub(super) row: review_comment::ActiveModel,
}

pub(super) struct NewRelease<'a> {
    pub(super) source_id: &'a str,
    pub(super) row: release::ActiveModel,
    /// It has no files left to download.
    pub(super) complete: bool,
}

pub(super) async fn write_issue(
    db: &DatabaseConnection,
    source: &SourceRepository<'_>,
    new: &NewIssue,
) -> Result<issue::Model> {
    let mut budget = ContentionBudget::for_request_write();
    loop {
        let attempt = budget.begin_attempt();
        let written = async {
            let txn = begin(db).await?;
            let rows = write_issue_rows(&txn, source, new).await;
            settle(txn, rows).await
        };
        match written.await {
            Ok(saved) => {
                crate::issue::service::count_opened(&saved);
                return Ok(saved);
            }
            Err(error) => go_again(error, &budget, attempt).await?,
        }
    }
}

pub(super) async fn write_pull_request(
    db: &DatabaseConnection,
    source: &SourceRepository<'_>,
    new: &NewPullRequest,
) -> Result<pull_request::Model> {
    let mut budget = ContentionBudget::for_request_write();
    loop {
        let attempt = budget.begin_attempt();
        let written = async {
            let txn = begin(db).await?;
            let rows = write_pull_request_rows(&txn, source, new).await;
            settle(txn, rows).await
        };
        match written.await {
            Ok(saved) => {
                crate::pull_request::service::count_opened(&saved);
                return Ok(saved);
            }
            Err(error) => go_again(error, &budget, attempt).await?,
        }
    }
}

/// Write a release. Its record is returned with it, for
/// [`imported_object_ops::finish`] once its files are here.
pub(super) async fn write_release(
    db: &DatabaseConnection,
    source: &SourceRepository<'_>,
    new: &NewRelease<'_>,
) -> Result<(i64, release::Model)> {
    let mut budget = ContentionBudget::for_request_write();
    loop {
        let attempt = budget.begin_attempt();
        let written = async {
            let txn = begin(db).await?;
            let rows = write_release_rows(&txn, source, new).await;
            settle(txn, rows).await
        };
        match written.await {
            Ok(saved) => return Ok(saved),
            Err(error) => go_again(error, &budget, attempt).await?,
        }
    }
}

async fn begin(db: &DatabaseConnection) -> Result<DatabaseTransaction> {
    db.begin()
        .await
        .context("db: begin the transaction of an imported object")
}

/// Commit what was written, or take all of it back.
async fn settle<T>(txn: DatabaseTransaction, written: Result<T>) -> Result<T> {
    match written {
        Ok(saved) => {
            txn.commit()
                .await
                .context("db: commit an imported object")?;
            Ok(saved)
        }
        Err(error) => {
            if let Err(rollback) = txn.rollback().await {
                return Err(error.context(format!(
                    "and the transaction of the imported object could not be rolled back: \
                     {rollback}"
                )));
            }
            Err(error)
        }
    }
}

/// Wait out a busy database, or hand `error` back. A number or a tag somebody
/// holds stays held, so that is final.
async fn go_again(error: anyhow::Error, budget: &ContentionBudget, attempt: usize) -> Result<()> {
    if classify_anyhow(&error) != Retry::AfterWaiting {
        return Err(error);
    }
    if !budget.may_retry() {
        return Err(error.context(budget.exhausted("write an imported object")));
    }
    Retry::AfterWaiting.wait(attempt).await;
    Ok(())
}

/// Leave out a milestone that is gone, and keep one that is here until `txn`
/// ends: the import read the milestones when it began, and somebody may have
/// deleted this one since. First in `txn`, as [`milestone_ops::hold`] asks, and with
/// the repository, which everything the import writes afterwards names and which comes
/// before what hangs on it ([`rg_db::namespace_locks`]).
async fn hold_milestone(
    txn: &DatabaseTransaction,
    repo_id: i64,
    id: &mut ActiveValue<Option<i64>>,
) -> Result<()> {
    if let Some(milestone) = id.try_as_ref().copied().flatten() {
        administration_ops::lock_repository(txn, repo_id).await?;
        if !milestone_ops::hold(txn, milestone).await? {
            *id = Set(None);
        }
    }
    Ok(())
}

async fn write_issue_rows(
    txn: &DatabaseTransaction,
    source: &SourceRepository<'_>,
    new: &NewIssue,
) -> Result<issue::Model> {
    let mut row = new.row.clone();
    hold_milestone(txn, source.repo_id, &mut row.milestone_id).await?;
    let record =
        imported_object_ops::begin(txn, source, ObjectKind::Issue, &new.number.to_string()).await?;
    let saved = crate::issue::service::insert_with_source_number(txn, new.number, row).await?;
    let parts = async {
        issue_label_ops::set_labels(txn, saved.id, new.label_ids.clone()).await?;
        record_people(txn, AssignedObject::Issue(saved.id), &new.people).await?;
        for comment in &new.comments {
            let mut row = comment.clone();
            row.issue_id = Set(saved.id);
            row.insert(txn).await.context("db: create issue comment")?;
        }
        Ok::<(), anyhow::Error>(())
    };
    parts.await.map_err(|error| error.context(PartRefused))?;
    imported_object_ops::finish(txn, record, saved.id, true).await?;
    Ok(saved)
}

async fn write_pull_request_rows(
    txn: &DatabaseTransaction,
    source: &SourceRepository<'_>,
    new: &NewPullRequest,
) -> Result<pull_request::Model> {
    let mut row = new.row.clone();
    hold_milestone(txn, source.repo_id, &mut row.milestone_id).await?;
    let number = new.number.to_string();
    let record = imported_object_ops::begin(txn, source, ObjectKind::PullRequest, &number).await?;
    let saved =
        crate::pull_request::service::insert_with_source_number(txn, new.number, row).await?;
    let parts = async {
        pr_label_ops::set_labels(txn, saved.id, new.label_ids.clone()).await?;
        record_people(txn, AssignedObject::PullRequest(saved.id), &new.people).await?;
        let mut reviews = Vec::with_capacity(new.reviews.len());
        for review in &new.reviews {
            let mut row = review.clone();
            row.pr_id = Set(saved.id);
            reviews.push(pr_review_ops::create(txn, row).await?.id);
        }
        let mut comments: Vec<i64> = Vec::with_capacity(new.line_comments.len());
        for comment in &new.line_comments {
            let mut row = comment.row.clone();
            row.pr_id = Set(saved.id);
            row.review_id = Set(*reviews
                .get(comment.review)
                .context("a line comment names a review that is not written")?);
            row.reply_to_id = Set(comment
                .reply_to
                .and_then(|answered| comments.get(answered).copied()));
            comments.push(review_comment_ops::create(txn, row).await?.id);
        }
        Ok::<(), anyhow::Error>(())
    };
    parts.await.map_err(|error| error.context(PartRefused))?;
    imported_object_ops::finish(txn, record, saved.id, new.complete).await?;
    Ok(saved)
}

async fn write_release_rows(
    txn: &DatabaseTransaction,
    source: &SourceRepository<'_>,
    new: &NewRelease<'_>,
) -> Result<(i64, release::Model)> {
    let record =
        imported_object_ops::begin(txn, source, ObjectKind::Release, new.source_id).await?;
    let saved = new
        .row
        .clone()
        .insert(txn)
        .await
        .context("db: create release")?;
    imported_object_ops::finish(txn, record, saved.id, new.complete).await?;
    Ok((record, saved))
}

/// Record who `object` was assigned to — or whose review it asked for — on its
/// source, as bylines (card_f6c67a05c6b0).
///
/// Never a local assignment: the source's `alice` is not this instance's, for
/// the reason `author_id` stays the importer.
async fn record_people(
    txn: &DatabaseTransaction,
    object: AssignedObject,
    people: &People,
) -> Result<()> {
    for (role, people) in people {
        let named = people
            .iter()
            .filter_map(|person| {
                Some(SourcePerson {
                    login: person.login.as_deref()?,
                    source_user_id: person.id,
                    service: person.service.as_deref()?,
                })
            })
            .collect::<Vec<_>>();
        imported_assignment_ops::record(txn, object, role, &named).await?;
    }
    Ok(())
}

//! card_e89af83e7919: the merge of a pull request closes the issues its
//! description names. How it is written is in
//! [`crate::common::merge_closes_issues`]; this is about the merges that come to it,
//! and about the ones that cannot write it.

use rg_core::pull_request::{merge_pr, settle_stale_merges, MergeStrategy};
use rg_db::entities::{issue, pull_request};
use rg_db::ops::{issue_ops, pull_request_ops};
use sea_orm::{ActiveValue::Set, ConnectionTrait as _};

use crate::auto_merge_head_pinning_tests::{fixture, Fixture};
use crate::common::{merge_closes_issues, migrated_sqlite};

#[tokio::test]
async fn sqlite_ends_a_merge_and_closes_its_issues() {
    let dir = tempfile::tempdir().unwrap();
    let db = migrated_sqlite(&dir.path().join("closing.db"), 4).await;
    merge_closes_issues::a_merge_closes_its_issues(&db).await;
}

/// The pull request of `name`, whose merge closes the issue that is returned.
async fn closing(name: &str) -> (Fixture, i64) {
    let f = fixture(name).await;
    let issue = rg_core::issue::create_issue(
        &f.db,
        f.repo.id,
        f.owner.id,
        "broken".to_string(),
        None,
        None,
        None,
    )
    .await
    .expect("open an issue");
    let body = Some(format!("It works now.\n\nCloses #{}", issue.number));
    let body = pull_request::ActiveModel {
        body: Set(body),
        ..Default::default()
    };
    let pull = pull(&f).await;
    assert!(pull_request_ops::change(&f.db, pull.id, None, body)
        .await
        .unwrap());
    (f, issue.id)
}

async fn pull(f: &Fixture) -> pull_request::Model {
    pull_request_ops::find_by_repo_and_number(&f.db, f.repo.id, 1)
        .await
        .unwrap()
        .unwrap()
}

async fn issue_row(f: &Fixture, id: i64) -> issue::Model {
    issue_ops::find_by_id(&f.db, id).await.unwrap().unwrap()
}

async fn merge(f: &Fixture) {
    let (owner, repo) = (&f.owner.username, &f.repo.name);
    let merged = merge_pr(
        &f.db,
        &f.repo_root,
        owner,
        repo,
        1,
        f.owner.id,
        MergeStrategy::Merge,
        None,
        None,
        &Default::default(),
    )
    .await
    .expect("whatever becomes of the issues, the merge took place");
    assert!(merged.base_ref_update.is_some());
}

async fn settle(f: &Fixture) {
    settle_stale_merges(&f.db, &f.repo_root, None)
        .await
        .expect("finish what was left");
}

#[tokio::test]
async fn a_merge_closes_what_the_description_names() {
    let (f, issue) = closing("closes").await;

    merge(&f).await;

    let pull = pull(&f).await;
    assert_eq!(pull.state, "merged");
    let row = issue_row(&f, issue).await;
    assert_eq!(row.state, "closed");
    assert_eq!(row.closed_by_pull_id, Some(pull.id));
}

/// The issue cannot be written: the merge is made all the same, and the next pass
/// closes the issue.
#[tokio::test]
async fn an_issue_that_cannot_be_closed_fails_no_merge() {
    let (f, issue) = closing("faulty").await;
    f.db.execute_unprepared(
        "CREATE TRIGGER issue_outage BEFORE UPDATE ON issues \
         BEGIN SELECT RAISE(ABORT, 'the issues are out of order'); END",
    )
    .await
    .unwrap();

    merge(&f).await;
    settle(&f).await;

    let row = pull(&f).await;
    assert_eq!(row.state, "merged");
    assert!(row.closing_issues.is_some(), "it is not forgotten");
    assert_eq!(issue_row(&f, issue).await.state, "open");

    f.db.execute_unprepared("DROP TRIGGER issue_outage")
        .await
        .unwrap();
    settle(&f).await;
    let pull = pull(&f).await;
    assert_eq!(pull.closing_issues, None);
    let row = issue_row(&f, issue).await;
    assert_eq!(row.state, "closed");
    assert_eq!(row.closed_by_pull_id, Some(pull.id));

    // Opened again, it stays open: the merge has closed it once.
    let state = Some("open".to_string());
    let (owner, repo) = (&f.owner.username, &f.repo.name);
    rg_core::issue::update_issue(
        &f.db, owner, repo, row.number, None, None, state, None, None, None, None, None,
    )
    .await
    .expect("open the issue again");
    settle(&f).await;
    let row = issue_row(&f, issue).await;
    assert_eq!(
        (row.state.as_str(), row.closed_by_pull_id, row.closed_at),
        ("open", None, None)
    );
}

/// The `COMMIT` of both is refused. Nothing of it is there, so the pull request is
/// written alone.
#[tokio::test]
async fn a_refused_commit_leaves_the_issue_to_the_next_pass() {
    let (f, issue) = closing("commit").await;
    f.db.execute_unprepared(
        "CREATE TABLE outage_parent (id INTEGER PRIMARY KEY); \
         CREATE TABLE outage (parent_id INTEGER \
             REFERENCES outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
         CREATE TRIGGER commit_outage AFTER UPDATE ON issues \
         BEGIN INSERT INTO outage VALUES (1); END",
    )
    .await
    .unwrap();

    merge(&f).await;

    let row = pull(&f).await;
    assert_eq!(row.state, "merged");
    assert!(row.closing_issues.is_some());
    assert_eq!(issue_row(&f, issue).await.state, "open");

    f.db.execute_unprepared("DROP TRIGGER commit_outage")
        .await
        .unwrap();
    settle(&f).await;
    assert_eq!(issue_row(&f, issue).await.state, "closed");
}

/// Nothing of the merge could be written but that it began, as when the server
/// dies: whoever finds it closes the issue with it.
#[tokio::test]
async fn an_interrupted_merge_closes_its_issues_when_it_is_settled() {
    let (f, issue) = closing("cut").await;
    f.db.execute_unprepared(
        "CREATE TRIGGER pull_outage BEFORE UPDATE ON pull_requests WHEN new.state = 'merged' \
         BEGIN SELECT RAISE(ABORT, 'the pull requests are out of order'); END",
    )
    .await
    .unwrap();
    merge(&f).await;
    assert_eq!(pull(&f).await.state, "merging");
    assert_eq!(issue_row(&f, issue).await.state, "open");

    f.db.execute_unprepared("DROP TRIGGER pull_outage")
        .await
        .unwrap();
    settle(&f).await;

    let pull = pull(&f).await;
    assert_eq!((pull.state.as_str(), pull.closing_issues), ("merged", None));
    assert_eq!(issue_row(&f, issue).await.closed_by_pull_id, Some(pull.id));
}

/// An earlier version could write another state over `merged`. Putting it right is
/// not a merge.
#[tokio::test]
async fn a_state_put_right_closes_nothing() {
    let (f, issue) = closing("right").await;
    let changed = pull_request::ActiveModel {
        state: Set("closed".to_string()),
        merge_commit_sha: Set(Some("a".repeat(40))),
        closing_issues: Set(Some("[1]".to_string())),
        ..Default::default()
    };
    let id = pull(&f).await.id;
    assert!(pull_request_ops::change(&f.db, id, None, changed)
        .await
        .unwrap());

    settle(&f).await;
    settle(&f).await;

    let pull = pull(&f).await;
    assert_eq!((pull.state.as_str(), pull.closing_issues), ("merged", None));
    assert_eq!(issue_row(&f, issue).await.state, "open");
}

/// Nobody can tell the end of the merge, and somebody closes the pull request. With
/// that the merge closes nothing any more, whatever comes to light later.
#[tokio::test]
async fn a_pull_request_closed_by_hand_forgets_its_issues() {
    let (f, _) = closing("byhand").await;
    let undecided = pull_request::ActiveModel {
        state: Set("merging".to_string()),
        closing_issues: Set(Some("[1]".to_string())),
        ..Default::default()
    };
    let id = pull(&f).await.id;
    assert!(pull_request_ops::change(&f.db, id, None, undecided)
        .await
        .unwrap());

    let (owner, repo) = (&f.owner.username, &f.repo.name);
    let state = Some("closed".to_string());
    rg_core::pull_request::update_pr(
        &f.db,
        &f.repo_root,
        owner,
        repo,
        1,
        None,
        None,
        state,
        None,
        f.owner.id,
        None,
    )
    .await
    .expect("close the pull request");

    let pull = pull(&f).await;
    assert_eq!((pull.state.as_str(), pull.closing_issues), ("closed", None));
}

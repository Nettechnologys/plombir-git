//! What the end of a merge writes: the pull request is merged, and the issues its
//! description names are closed (card_e89af83e7919).
//!
//! Four databases have to pass these: SQLite in the ordinary run, the others from
//! `multi_backend_smoke`.

use std::time::Duration;

use rg_db::entities::{issue, milestone, pull_request, repository};
use rg_db::ops::{issue_ops, merge_completion_ops, milestone_ops, pull_request_ops};
use rg_db::DatabaseConnection;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ColumnTrait as _, ConnectionTrait as _};
use sea_orm::{DatabaseBackend, EntityTrait as _, QueryFilter as _, TransactionTrait as _};

/// How long somebody who has to wait is watched.
const WAITING: Duration = Duration::from_secs(1);
/// Longer than any database here waits for a row lock by default.
const STEP: Duration = Duration::from_secs(120);

/// A repository of its own, so that a database other tests use does not matter.
struct Repository {
    db: DatabaseConnection,
    owner: i64,
    id: i64,
}

impl Repository {
    async fn new(db: &DatabaseConnection) -> Self {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let owner = format!("closer{}", &suffix[..10]);
        let email = format!("{owner}@example.invalid");
        let owner = rg_db::ops::user_ops::create_user(db, &owner, &email, "", "Closer")
            .await
            .expect("create the owner")
            .id;
        Self {
            db: db.clone(),
            owner,
            id: repository_of(db, owner, "app").await,
        }
    }

    async fn issue(&self, number: i64) -> i64 {
        issue_in(&self.db, self.owner, self.id, number).await
    }

    async fn pull(&self, number: i64, base: &str, description: &str) -> i64 {
        let now = chrono::Utc::now();
        pull_request::ActiveModel {
            repo_id: Set(self.id),
            number: Set(number),
            title: Set("a change".to_string()),
            body: Set(Some(description.to_string())),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            author_id: Set(self.owner),
            head_branch: Set(format!("topic-{number}")),
            base_branch: Set(base.to_string()),
            head_is_external: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .expect("create a pull request")
        .id
    }

    async fn claimed(&self, number: i64, description: &str) -> i64 {
        let id = self.pull(number, "main", description).await;
        assert!(self.claim(id).await);
        id
    }

    async fn claim(&self, pull: i64) -> bool {
        pull_request_ops::claim_merge(&self.db, pull, "merge", None, numbers)
            .await
            .expect("claim the merge")
    }

    async fn pull_row(&self, id: i64) -> pull_request::Model {
        pull_request_ops::find_by_id(&self.db, id)
            .await
            .unwrap()
            .expect("the pull request")
    }

    /// Whether it is closed, and by which pull request.
    async fn closed(&self, issue: i64) -> (bool, Option<i64>) {
        let row = issue_ops::find_by_id(&self.db, issue)
            .await
            .unwrap()
            .expect("the issue");
        assert_eq!(row.state == "closed", row.closed_at.is_some(), "{row:?}");
        (row.state == "closed", row.closed_by_pull_id)
    }

    async fn complete(&self, pull: i64) -> merge_completion_ops::Completed {
        merge_completion_ops::complete(&self.db, pull, merged())
            .await
            .expect("mark the pull request merged")
    }
}

async fn repository_of(db: &DatabaseConnection, owner: i64, name: &str) -> i64 {
    let now = chrono::Utc::now();
    let repository = repository::ActiveModel {
        owner_id: Set(owner),
        name: Set(name.to_string()),
        is_private: Set(false),
        default_branch: Set("main".to_string()),
        stars_count: Set(0),
        forks_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    rg_db::ops::repo_ops::create(db, repository)
        .await
        .expect("create a repository")
        .id
}

async fn issue_in(db: &DatabaseConnection, author: i64, repo: i64, number: i64) -> i64 {
    let now = chrono::Utc::now();
    issue::ActiveModel {
        repo_id: Set(repo),
        number: Set(number),
        title: Set(format!("issue {number}")),
        state: Set("open".to_string()),
        author_id: Set(author),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("create an issue")
    .id
}

/// The descriptions here are numbers alone: how they are written is somebody
/// else's test.
fn numbers(description: &str) -> Vec<i64> {
    let words = description.split_whitespace();
    words.map(|word| word.parse().unwrap()).collect()
}

fn merged() -> pull_request::ActiveModel {
    pull_request::ActiveModel {
        state: Set("merged".to_string()),
        merge_commit_sha: Set(Some("a".repeat(40))),
        merged_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
}

pub async fn a_merge_closes_its_issues(db: &DatabaseConnection) {
    what_is_closed_is_decided_when_the_merge_begins(db).await;
    a_merge_closes_the_open_issues_and_no_other(db).await;
    an_issue_opened_since_the_merge_began_stays_open(db).await;
    a_merge_that_waits_for_somebody_opening_an_issue_leaves_it_open(db).await;
    an_issue_forgets_who_closed_it_once_it_is_open(db).await;
    issues_that_cannot_be_closed_keep_no_merge_back(db).await;
    a_commit_under_way_is_waited_for(db).await;
    a_merge_waits_for_a_milestone_holding_nothing_it_needs(db).await;
    a_merge_goes_through_beside_a_deleted_issue(db).await;
}

/// One of the issues is deleted by an administrator: before the merge has ended, or
/// while its end waits for that very issue.
async fn a_merge_goes_through_beside_a_deleted_issue(db: &DatabaseConnection) {
    for under_way in [false, true] {
        let repo = Repository::new(db).await;
        let (deleted, other) = (repo.issue(1).await, repo.issue(2).await);
        let pull = repo.claimed(1, "1 2").await;
        let delete = |id| {
            let (db, by, repo) = (db.clone(), Some(repo.owner), repo.id);
            async move { issue_ops::delete_with_attachments(&db, by, repo, id).await }
        };
        let completed = if under_way {
            let holding = db.begin().await.expect("begin");
            issue::Entity::update_many()
                .col_expr(issue::Column::Title, Expr::value("held"))
                .filter(issue::Column::Id.eq(deleted))
                .exec(&holding)
                .await
                .expect("hold the issue");
            let deleting = tokio::spawn(delete(deleted));
            let merging = tokio::spawn({
                let db = db.clone();
                async move { merge_completion_ops::complete(&db, pull, merged()).await }
            });
            tokio::time::sleep(WAITING).await;
            assert!(!deleting.is_finished() && !merging.is_finished());
            holding.commit().await.expect("commit");
            let (gone, completed) =
                tokio::time::timeout(STEP, async { tokio::join!(deleting, merging) })
                    .await
                    .expect("both end");
            assert!(gone.expect("no panic").expect("delete it").is_some());
            completed.expect("no panic").expect("mark it merged")
        } else {
            assert!(delete(deleted).await.expect("delete it").is_some());
            repo.complete(pull).await
        };

        assert_eq!(completed.pull_request.state, "merged", "{under_way}");
        assert_eq!(repo.pull_row(pull).await.closing_issues, None);
        assert_eq!(repo.closed(other).await, (true, Some(pull)), "{under_way}");
        assert!(issue_ops::find_by_id(db, deleted).await.unwrap().is_none());
    }
}

async fn what_is_closed_is_decided_when_the_merge_begins(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    for number in [1, 2] {
        repo.issue(number).await;
    }

    let pull = repo.claimed(1, "2 1 77").await;
    assert_eq!(
        repo.pull_row(pull).await.closing_issues.as_deref(),
        Some("[1,2]"),
        "77 is nobody's number"
    );
    // Not open any more, and not claimed a second time.
    assert!(!repo.claim(pull).await);
    pull_request_ops::restore_merge_claim(db, pull)
        .await
        .unwrap();
    let row = repo.pull_row(pull).await;
    assert_eq!((row.state.as_str(), row.closing_issues), ("open", None));

    let elsewhere = repo.pull(2, "release", "1").await;
    assert!(repo.claim(elsewhere).await);
    assert_eq!(repo.pull_row(elsewhere).await.closing_issues, None);

    // From here on neither the description nor the default branch has a say.
    let issue = repo.issue(3).await;
    let pull = repo.claimed(3, "3").await;
    let edited = pull_request::ActiveModel {
        body: Set(Some("1".to_string())),
        ..Default::default()
    };
    assert!(pull_request_ops::change(db, pull, None, edited)
        .await
        .unwrap());
    repository::Entity::update_many()
        .col_expr(repository::Column::DefaultBranch, Expr::value("release"))
        .filter(repository::Column::Id.eq(repo.id))
        .exec(db)
        .await
        .unwrap();
    let completed = repo.complete(pull).await;
    let closed: Vec<i64> = completed.closed.iter().map(|issue| issue.id).collect();
    assert_eq!(closed, [issue]);
}

async fn a_merge_closes_the_open_issues_and_no_other(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let (first, second, other) = (
        repo.issue(1).await,
        repo.issue(2).await,
        repo.issue(3).await,
    );
    let elsewhere = repository_of(db, repo.owner, "other").await;
    let elsewhere = issue_in(db, repo.owner, elsewhere, 1).await;
    let pull = repo.claimed(1, "1 2").await;
    // Closed by hand meanwhile: that is what it stays.
    assert!(issue_ops::set_state(db, second, "closed").await.unwrap());

    let completed = repo.complete(pull).await;

    assert_eq!(completed.pull_request.state, "merged");
    assert_eq!(completed.pull_request.closing_issues, None);
    let closed: Vec<i64> = completed.closed.iter().map(|issue| issue.id).collect();
    assert_eq!(closed, [first]);
    assert_eq!(completed.closed[0].state, "closed");
    assert_eq!(repo.closed(first).await, (true, Some(pull)));
    assert_eq!(repo.closed(second).await, (true, None));
    assert_eq!(repo.closed(other).await, (false, None));
    assert_eq!(repo.closed(elsewhere).await, (false, None));

    // Two pull requests name one issue, and one of them closes it.
    let late = repo.claimed(2, "1 3").await;
    let completed = repo.complete(late).await;
    let closed: Vec<i64> = completed.closed.iter().map(|issue| issue.id).collect();
    assert_eq!(closed, [other]);
    assert_eq!(repo.closed(first).await, (true, Some(pull)));
}

/// Whatever is left to be closed: before the merge has ended, and after it if the
/// issues could not be closed with it.
async fn an_issue_opened_since_the_merge_began_stays_open(db: &DatabaseConnection) {
    for left in [false, true] {
        let repo = Repository::new(db).await;
        let (was_closed, opened, other) = (
            repo.issue(1).await,
            repo.issue(2).await,
            repo.issue(3).await,
        );
        let elsewhere = Repository::new(db).await;
        elsewhere.issue(2).await;
        let namesake = elsewhere.claimed(1, "2").await;
        issue_ops::set_state(db, was_closed, "closed")
            .await
            .unwrap();
        let pull = repo.claimed(1, "1 2 3").await;
        assert_eq!(
            repo.pull_row(pull).await.closing_issues.as_deref(),
            Some("[2,3]"),
            "one that is closed already is not the merge's to close"
        );
        let alone = repo.claimed(2, "2").await;
        if left {
            for pull in [pull, alone] {
                assert!(
                    pull_request_ops::change(db, pull, Some("merging"), merged())
                        .await
                        .unwrap()
                );
            }
        }

        assert!(issue_ops::set_state(db, was_closed, "open").await.unwrap());
        assert!(issue_ops::set_state(db, opened, "closed").await.unwrap());
        assert!(issue_ops::set_state(db, opened, "open").await.unwrap());

        let closing = |repo: &Repository, pull| {
            let db = repo.db.clone();
            async move {
                let row = pull_request_ops::find_by_id(&db, pull).await.unwrap();
                row.unwrap().closing_issues
            }
        };
        assert_eq!(closing(&repo, pull).await.as_deref(), Some("[3]"));
        assert_eq!(closing(&repo, alone).await, None, "nothing is left of it");
        assert_eq!(
            closing(&elsewhere, namesake).await.as_deref(),
            Some("[2]"),
            "the issue of another repository"
        );
        let closed = if left {
            merge_completion_ops::close_left_issues(db, pull)
                .await
                .unwrap()
        } else {
            repo.complete(pull).await.closed
        };
        let closed: Vec<i64> = closed.iter().map(|issue| issue.id).collect();
        assert_eq!(closed, [other], "{left}");
        assert_eq!(repo.closed(was_closed).await, (false, None), "{left}");
        assert_eq!(repo.closed(opened).await, (false, None), "{left}");
    }
}

/// The merge has read what it closes and comes to an issue that somebody is just
/// opening again.
async fn a_merge_that_waits_for_somebody_opening_an_issue_leaves_it_open(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let (opened, other) = (repo.issue(1).await, repo.issue(2).await);
    let pull = repo.claimed(1, "1 2").await;
    issue_ops::set_state(db, opened, "closed").await.unwrap();
    let opening = db.begin().await.expect("begin");
    assert!(issue_ops::set_state(&opening, opened, "open")
        .await
        .unwrap());

    let merging = tokio::spawn({
        let db = db.clone();
        async move { merge_completion_ops::complete(&db, pull, merged()).await }
    });
    tokio::time::sleep(WAITING).await;
    assert!(!merging.is_finished(), "it waits for the issue");
    opening.commit().await.expect("commit");
    let completed = tokio::time::timeout(STEP, merging)
        .await
        .expect("it ends")
        .expect("no panic")
        .expect("mark the pull request merged");

    assert_eq!(completed.pull_request.state, "merged");
    let closed: Vec<i64> = completed.closed.iter().map(|issue| issue.id).collect();
    assert_eq!(closed, [other]);
    assert_eq!(repo.closed(opened).await, (false, None));
}

async fn an_issue_forgets_who_closed_it_once_it_is_open(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let issue = repo.issue(1).await;
    let pull = repo.claimed(1, "1").await;
    repo.complete(pull).await;

    // It is closed already, so this changes nothing of it.
    assert!(!issue_ops::set_state(db, issue, "closed").await.unwrap());
    assert_eq!(repo.closed(issue).await, (true, Some(pull)));
    assert!(issue_ops::set_state(db, issue, "open").await.unwrap());
    assert_eq!(repo.closed(issue).await, (false, None));
    assert!(issue_ops::set_state(db, issue, "closed").await.unwrap());
    assert_eq!(repo.closed(issue).await, (true, None));
}

async fn issues_that_cannot_be_closed_keep_no_merge_back(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let issue = repo.issue(1).await;
    let pull = repo.claimed(1, "1").await;
    let write_down = |what: &'static str| {
        let numbers = pull_request::ActiveModel {
            closing_issues: Set(Some(what.to_string())),
            ..Default::default()
        };
        pull_request_ops::change(db, pull, None, numbers)
    };
    write_down("nobody can read this").await.unwrap();

    let completed = repo.complete(pull).await;

    assert_eq!(completed.pull_request.state, "merged");
    assert!(completed.closed.is_empty());
    assert_eq!(repo.closed(issue).await, (false, None));
    let left = || async {
        let mut left = pull_request_ops::list_merged_with_issues_to_close(db)
            .await
            .unwrap();
        left.retain(|id| *id == pull);
        left
    };
    assert_eq!(left().await, [pull]);
    assert!(merge_completion_ops::close_left_issues(db, pull)
        .await
        .is_err());

    write_down("[1]").await.unwrap();
    let closed = merge_completion_ops::close_left_issues(db, pull)
        .await
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(repo.closed(issue).await, (true, Some(pull)));
    assert!(left().await.is_empty());
    let again = merge_completion_ops::close_left_issues(db, pull)
        .await
        .unwrap();
    assert!(again.is_empty());
}

/// Somebody's `COMMIT` was not answered and is still to be carried out, or to be
/// undone. Whoever comes next learns which, and either way the issue is closed
/// once and named once.
async fn a_commit_under_way_is_waited_for(db: &DatabaseConnection) {
    for goes_through in [true, false] {
        let repo = Repository::new(db).await;
        let issue = repo.issue(1).await;
        let pull = repo.claimed(1, "1").await;
        let in_flight = db.begin().await.expect("begin");
        issue::Entity::update_many()
            .col_expr(issue::Column::State, Expr::value("closed"))
            .col_expr(
                issue::Column::ClosedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(issue::Column::ClosedByPullId, Expr::value(Some(pull)))
            .filter(issue::Column::Id.eq(issue))
            .exec(&in_flight)
            .await
            .expect("close the issue");
        pull_request::Entity::update_many()
            .set(merged())
            .col_expr(
                pull_request::Column::ClosingIssues,
                Expr::value(Option::<String>::None),
            )
            .filter(pull_request::Column::Id.eq(pull))
            .exec(&in_flight)
            .await
            .expect("mark the pull request");

        let next = tokio::spawn({
            let db = db.clone();
            async move { merge_completion_ops::complete(&db, pull, merged()).await }
        });
        tokio::time::sleep(WAITING).await;
        assert!(!next.is_finished(), "nobody knows how it ends yet");
        if goes_through {
            in_flight.commit().await.expect("commit");
        } else {
            in_flight.rollback().await.expect("roll back");
        }
        let completed = tokio::time::timeout(STEP, next)
            .await
            .expect("it ends")
            .expect("no panic")
            .expect("mark the pull request merged");

        assert_eq!(completed.pull_request.state, "merged", "{goes_through}");
        assert_eq!(completed.closed.len(), 1, "{goes_through}");
        assert_eq!(repo.closed(issue).await, (true, Some(pull)));
        assert_eq!(repo.pull_row(pull).await.closing_issues, None);
    }
}

/// The deletion of a milestone holds its issues and goes on to its pull requests.
/// A merge that waits for the issues must not have the pull request yet.
async fn a_merge_waits_for_a_milestone_holding_nothing_it_needs(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let now = chrono::Utc::now();
    let milestone = milestone::ActiveModel {
        repo_id: Set(repo.id),
        title: Set("v1".to_string()),
        state: Set("open".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("create a milestone")
    .id;
    let issues = [repo.issue(1).await, repo.issue(2).await];
    let pull = repo.claimed(1, "2 1").await;
    issue::Entity::update_many()
        .col_expr(issue::Column::MilestoneId, Expr::value(milestone))
        .filter(issue::Column::RepoId.eq(repo.id))
        .exec(db)
        .await
        .unwrap();
    pull_request::Entity::update_many()
        .col_expr(pull_request::Column::MilestoneId, Expr::value(milestone))
        .filter(pull_request::Column::Id.eq(pull))
        .exec(db)
        .await
        .unwrap();

    // SQLite has one writer and no rows to hold.
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        let deleting = db.begin().await.expect("begin");
        issue::Entity::update_many()
            .col_expr(issue::Column::MilestoneId, Expr::value(Option::<i64>::None))
            .filter(issue::Column::Id.eq(issues[1]))
            .exec(&deleting)
            .await
            .expect("hold the later issue");
        let merging = tokio::spawn({
            let db = db.clone();
            async move { merge_completion_ops::complete(&db, pull, merged()).await }
        });
        tokio::time::sleep(WAITING).await;
        assert!(!merging.is_finished(), "it waits for the issue");
        deleting
            .execute_unprepared(&format!(
                "SELECT id FROM pull_requests WHERE id = {pull} FOR UPDATE NOWAIT"
            ))
            .await
            .expect("the pull request is nobody's while the merge waits for an issue");
        deleting.rollback().await.expect("roll back");
        let completed = tokio::time::timeout(STEP, merging)
            .await
            .expect("it ends")
            .expect("no panic")
            .expect("mark the pull request merged");
        assert_eq!(completed.closed.len(), 2);
        for issue in issues {
            issue_ops::set_state(db, issue, "open").await.unwrap();
        }
    }

    // The two at once.
    let pull = repo.claimed(2, "1 2").await;
    let (completed, deleted) = tokio::join!(
        merge_completion_ops::complete(db, pull, merged()),
        milestone_ops::delete_by_id(db, milestone)
    );
    assert!(deleted.expect("delete the milestone"));
    let completed = completed.expect("mark the pull request merged");
    assert_eq!(completed.closed.len(), 2);
    for issue in issues {
        assert_eq!(repo.closed(issue).await, (true, Some(pull)));
        let row = issue_ops::find_by_id(db, issue).await.unwrap().unwrap();
        assert_eq!(row.milestone_id, None);
    }
}

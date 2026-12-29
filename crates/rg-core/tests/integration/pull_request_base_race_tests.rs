//! card_5364c569f431: a branch is deleted while a pull request is opened into
//! it, with either of them ahead.
//!
//! The deletion counted the open pull requests first and moved the ref after,
//! and nothing kept one from being opened in between: the branch had not moved,
//! so the compare-and-swap of the ref saw nothing. Both sides look and write
//! under [`Subject::Bases`] now. The tests hold that lock as the one that is
//! ahead, do what it would do, and let the other one go on.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rg_core::operation_lock::{self, Subject};
use rg_db::entities::pull_request;
use rg_db::ops::pull_request_ops;
use rg_db::DatabaseConnection;
use sea_orm::{EntityTrait, Set};

use crate::common::git;

/// Long enough for a step that is not waiting to have finished.
const SETTLED: Duration = Duration::from_millis(500);

struct Fixture {
    dir: tempfile::TempDir,
    db: DatabaseConnection,
    owner: i64,
    repo: i64,
    bare: PathBuf,
}

impl Fixture {
    /// A repository with `main`, `next` at the same commit, and `topic`.
    async fn create() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::common::migrated_sqlite(&dir.path().join("test.db"), 4).await;
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "baseowner",
            "baseowner@example.invalid",
            "",
            "Owner",
        )
        .await
        .unwrap()
        .id;
        let root = dir.path().join("repos");
        let repo =
            rg_core::repo::service::create_repo(&db, owner, "race", None, false, &root, None)
                .await
                .unwrap()
                .id;
        let bare = root.join("baseowner/race.git");
        let work = dir.path().join("work");
        git(&["init", "-q", "-b", "main", work.to_str().unwrap()], None);
        let work = work.as_path();
        for (branch, file) in [("main", "a"), ("next", ""), ("topic", "b")] {
            if branch != "main" {
                git(&["checkout", "-q", "-b", branch], Some(work));
            }
            if !file.is_empty() {
                std::fs::write(work.join(file), file).unwrap();
                git(&["add", "."], Some(work));
                git(
                    &[
                        "-c",
                        "user.name=Race",
                        "-c",
                        "user.email=race@example.invalid",
                        "commit",
                        "-qm",
                        file,
                    ],
                    Some(work),
                );
            }
            git(&["push", "-q", bare.to_str().unwrap(), branch], Some(work));
        }
        Self {
            dir,
            db,
            owner,
            repo,
            bare,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repos")
    }

    fn has(&self, branch: &str) -> bool {
        rg_core::repo::service::try_get_branch_sha(&self.bare, branch)
            .unwrap()
            .is_some()
    }

    async fn open(&self) -> anyhow::Result<pull_request::Model> {
        open(&self.db, &self.root(), self.repo, self.owner).await
    }

    async fn set_state(&self, pr: i64, state: &str) {
        let change = pull_request::ActiveModel {
            state: Set(state.to_string()),
            ..Default::default()
        };
        assert!(pull_request_ops::change(&self.db, pr, None, change)
            .await
            .unwrap());
    }

    async fn state(&self, pr: i64) -> String {
        pull_request_ops::find_by_id(&self.db, pr)
            .await
            .unwrap()
            .unwrap()
            .state
    }
}

async fn open(
    db: &DatabaseConnection,
    root: &Path,
    repo: i64,
    owner: i64,
) -> anyhow::Result<pull_request::Model> {
    rg_core::pull_request::create_pr(
        db,
        root,
        repo,
        owner,
        "Topic".to_string(),
        None,
        "topic".to_string(),
        "next".to_string(),
        None,
        false,
        None,
        None,
        None,
    )
    .await
}

fn assert_conflict(error: &anyhow::Error, says: &str) {
    assert!(
        error.downcast_ref::<rg_core::error::Conflict>().is_some()
            && format!("{error:#}").contains(says),
        "{error:#}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_sees_the_pull_request_that_is_being_opened() {
    let fixture = Fixture::create().await;
    let pr = fixture.open().await.unwrap().id;
    fixture.set_state(pr, "closed").await;

    let ahead = operation_lock::take(&fixture.root(), Subject::Bases(fixture.repo))
        .await
        .unwrap();
    let (db, bare, repo, owner) = (
        fixture.db.clone(),
        fixture.bare.clone(),
        fixture.repo,
        fixture.owner,
    );
    let deleting = tokio::spawn(async move {
        rg_core::repo::refs::delete_branch(&db, &bare, repo, Some(owner), "next").await
    });
    tokio::time::sleep(SETTLED).await;
    assert!(!deleting.is_finished(), "a deletion did not wait");
    assert!(fixture.has("next"));
    fixture.set_state(pr, "open").await;
    drop(ahead);

    let refused = deleting.await.unwrap().unwrap_err();
    assert_conflict(
        &refused,
        "branch 'next' is the base of 1 open pull request(s)",
    );
    assert!(fixture.has("next"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_sees_the_deletion_that_is_under_way() {
    let fixture = Fixture::create().await;
    let closed = fixture.open().await.unwrap();
    fixture.set_state(closed.id, "closed").await;

    let ahead = operation_lock::take(&fixture.root(), Subject::Bases(fixture.repo))
        .await
        .unwrap();
    let (db, root, repo, owner) = (
        fixture.db.clone(),
        fixture.root(),
        fixture.repo,
        fixture.owner,
    );
    let opening = tokio::spawn(async move { open(&db, &root, repo, owner).await });
    let (db, root, number) = (fixture.db.clone(), fixture.root(), closed.number);
    let reopening = tokio::spawn(async move {
        rg_core::pull_request::update_pr(
            &db,
            &root,
            repo,
            number,
            None,
            None,
            Some("open".to_string()),
            None,
            None,
            None,
            owner,
            None,
        )
        .await
    });
    tokio::time::sleep(SETTLED).await;
    assert!(!opening.is_finished(), "a new pull request did not wait");
    assert!(!reopening.is_finished(), "a reopened one did not wait");
    git(
        &["update-ref", "-d", "refs/heads/next"],
        Some(&fixture.bare),
    );
    drop(ahead);

    for refused in [
        opening.await.unwrap().unwrap_err(),
        reopening.await.unwrap().unwrap_err(),
    ] {
        assert_conflict(&refused, "base branch 'next' not found");
    }
    assert_eq!(fixture.state(closed.id).await, "closed");
    let rows = pull_request::Entity::find().all(&fixture.db).await.unwrap();
    assert_eq!(
        rows.len(),
        1,
        "nothing was opened into a branch that is gone"
    );
}

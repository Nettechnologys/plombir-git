//! card_67ac65da9504: the daily pass puts every commit that pull requests name
//! on a ref. The rows here are written without refs, as every pull request older
//! than those refs was, and as a crash between a row and its ref leaves one.

use std::path::{Path, PathBuf};

use rg_core::pull_request::held_commits::reconcile;
use rg_db::entities::{pr_review, pull_request, repository, user};
use sea_orm::{ActiveModelTrait, Set};

struct Fixture {
    _directory: tempfile::TempDir,
    db: sea_orm::DatabaseConnection,
    repo_root: PathBuf,
    owner: user::Model,
    repo: repository::Model,
    bare: PathBuf,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run_with_env(
            args,
            Some(repo),
            &[
                ("GIT_AUTHOR_NAME", "backfill"),
                ("GIT_AUTHOR_EMAIL", "backfill@example.invalid"),
                ("GIT_COMMITTER_NAME", "backfill"),
                ("GIT_COMMITTER_EMAIL", "backfill@example.invalid"),
            ],
        )
        .expect("run git");
    assert!(
        output.success(),
        "git {args:?}: {}{}",
        output.stdout_str(),
        output.stderr_str()
    );
    output.stdout_str().trim().to_string()
}

fn holds(repo: &Path, commit: &str) -> bool {
    rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(&["cat-file", "-e", commit], Some(repo))
        .expect("run git")
        .success()
}

/// Every ref of the pull requests with its commit, one per line.
fn kept(repo: &Path) -> String {
    git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/plombir/",
        ],
    )
}

/// A commit on no branch, on top of `parent`.
fn commit(repo: &Path, parent: &str, message: &str) -> String {
    let tree = format!("{parent}^{{tree}}");
    git(repo, &["commit-tree", &tree, "-p", parent, "-m", message])
}

/// Delete everything no ref reaches, which the server itself never does.
fn prune(repo: &Path) {
    git(repo, &["gc", "-q", "--prune=now"]);
}

async fn repository_of(
    db: &sea_orm::DatabaseConnection,
    repo_root: &Path,
    name: &str,
) -> (user::Model, repository::Model, PathBuf) {
    let owner = rg_db::ops::user_ops::create_user(
        db,
        name,
        &format!("{name}@example.invalid"),
        "",
        "Backfill Owner",
    )
    .await
    .expect("create the owner");
    let repo =
        rg_core::repo::service::create_repo(db, owner.id, "proj", None, false, repo_root, None)
            .await
            .expect("create the repository");
    let bare = repo_root.join(format!("{name}/proj.git"));
    (owner, repo, bare)
}

async fn fixture() -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = crate::common::migrated_sqlite(&directory.path().join("test.db"), 2).await;
    let repo_root = directory.path().join("repos");
    let (owner, repo, bare) = repository_of(&db, &repo_root, "backfill").await;
    let tree = git(&bare, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let first = git(&bare, &["commit-tree", &tree, "-m", "first"]);
    git(&bare, &["update-ref", "refs/heads/main", &first]);
    Fixture {
        _directory: directory,
        db,
        repo_root,
        owner,
        repo,
        bare,
    }
}

impl Fixture {
    fn main(&self) -> String {
        git(&self.bare, &["rev-parse", "refs/heads/main"])
    }

    async fn pull_request(
        &self,
        number: i64,
        state: &str,
        head: Option<&str>,
    ) -> pull_request::Model {
        let now = chrono::Utc::now();
        rg_db::ops::pull_request_ops::create(
            &self.db,
            pull_request::ActiveModel {
                head_is_external: Set(false),
                id: sea_orm::NotSet,
                repo_id: Set(self.repo.id),
                number: Set(number),
                title: Set(format!("pull request {number}")),
                body: Set(None),
                state: Set(state.to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(self.owner.id),
                reviewer_id: Set(None),
                head_branch: Set("feature".to_string()),
                base_branch: Set("main".to_string()),
                head_sha: Set(head.map(str::to_string)),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(None),
                labels: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                merged_at: Set(None),
                closed_at: Set(None),
                original_author: sea_orm::NotSet,
                original_author_id: sea_orm::NotSet,
                original_service: sea_orm::NotSet,
                closing_issues: sea_orm::NotSet,
            },
        )
        .await
        .expect("create the pull request")
    }

    async fn reconcile(&self) {
        reconcile(&self.db, &self.repo_root, &self.repo)
            .await
            .expect("go over the pull requests");
    }
}

/// Everything a row names is held: the head, what a merge is shown from, and
/// the older head a review was written about. A second pass changes nothing.
#[tokio::test]
async fn commits_named_by_older_rows_are_put_on_refs() {
    let fixture = fixture().await;
    let bare = &fixture.bare;
    let reviewed = commit(bare, &fixture.main(), "the head that was reviewed");
    let head = commit(bare, &fixture.main(), "the head it was replaced by");
    let tip = commit(bare, &fixture.main(), "the tip it was merged onto");
    let merge = commit(bare, &tip, "the commit it became");
    let nobodys = commit(bare, &fixture.main(), "no pull request names this one");

    let mut merged: pull_request::ActiveModel =
        fixture.pull_request(1, "merged", Some(&head)).await.into();
    merged.base_sha = Set(Some(tip.clone()));
    merged.merge_commit_sha = Set(Some(merge.clone()));
    let merged = merged.update(&fixture.db).await.unwrap();
    rg_db::ops::pr_review_ops::create(
        &fixture.db,
        pr_review::ActiveModel {
            id: sea_orm::NotSet,
            pr_id: Set(merged.id),
            repo_id: Set(fixture.repo.id),
            reviewer_id: Set(fixture.owner.id),
            action: Set("comment".to_string()),
            body: Set(None),
            commit_id: Set(Some(reviewed.clone())),
            created_at: Set(chrono::Utc::now()),
            dismissed_at: Set(None),
            dismissed_by: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
        },
    )
    .await
    .expect("review the older head");

    fixture.reconcile().await;

    let id = merged.id;
    let expected = format!(
        "refs/plombir/pr/{id}/base {tip}\n\
         refs/plombir/pr/{id}/head {head}\n\
         refs/plombir/pr/{id}/merge {merge}\n\
         refs/plombir/pr/{id}/review/{reviewed} {reviewed}"
    );
    assert_eq!(kept(bare), expected);
    prune(bare);
    for commit in [&reviewed, &head, &tip, &merge] {
        assert!(holds(bare, commit));
    }
    assert!(!holds(bare, &nobodys), "the control: nothing was deleted");

    fixture.reconcile().await;
    assert_eq!(kept(bare), expected);
}

/// What git deleted before there were refs does not come back. The other pull
/// requests are held all the same.
#[tokio::test]
async fn a_commit_that_is_already_gone_holds_nothing_up() {
    let fixture = fixture().await;
    let head = commit(&fixture.bare, &fixture.main(), "still there");
    fixture
        .pull_request(
            1,
            "closed",
            Some("1111111111111111111111111111111111111111"),
        )
        .await;
    fixture.pull_request(2, "open", None).await;
    let held = fixture.pull_request(3, "closed", Some(&head)).await;

    fixture.reconcile().await;

    assert_eq!(
        kept(&fixture.bare),
        format!("refs/plombir/pr/{}/head {head}", held.id)
    );
}

/// A commit with a hole in its history cannot be put on a ref: every later
/// command that walks all refs would fail on it. One such pull request takes
/// no ref from another.
#[tokio::test]
async fn one_commit_that_cannot_be_held_takes_no_ref_from_another() {
    let fixture = fixture().await;
    let missing = commit(&fixture.bare, &fixture.main(), "about to go missing");
    let broken = commit(&fixture.bare, &missing, "its parent is missing");
    let head = commit(&fixture.bare, &fixture.main(), "whole");
    let (fanout, rest) = missing.split_at(2);
    std::fs::remove_file(fixture.bare.join("objects").join(fanout).join(rest)).unwrap();
    fixture.pull_request(1, "closed", Some(&broken)).await;
    let held = fixture.pull_request(2, "closed", Some(&head)).await;

    fixture.reconcile().await;

    assert_eq!(
        kept(&fixture.bare),
        format!("refs/plombir/pr/{}/head {head}", held.id)
    );
}

/// The head of a fork's pull request nobody has opened is only in the fork.
#[tokio::test]
async fn a_head_that_is_only_in_the_fork_is_brought_over() {
    let fixture = fixture().await;
    let (_, fork, fork_path) =
        repository_of(&fixture.db, &fixture.repo_root, "backfill-fork").await;
    let from = fixture.bare.to_str().unwrap();
    git(&fork_path, &["fetch", "-q", from, "main:refs/heads/main"]);
    let head = commit(&fork_path, "refs/heads/main", "only in the fork");
    let ahead = commit(&fork_path, &head, "pushed since, its hook still to run");
    git(&fork_path, &["update-ref", "refs/heads/feature", &ahead]);
    let mut from_fork: pull_request::ActiveModel =
        fixture.pull_request(1, "open", Some(&head)).await.into();
    from_fork.head_repo_id = Set(Some(fork.id));
    let from_fork = from_fork.update(&fixture.db).await.unwrap();

    fixture.reconcile().await;

    assert_eq!(
        kept(&fixture.bare),
        format!("refs/plombir/pr/{}/head {head}", from_fork.id)
    );
    prune(&fixture.bare);
    assert!(holds(&fixture.bare, &head));
    assert_eq!(git(&fixture.bare, &["for-each-ref", "refs/forks/"]), "");
}

/// card_0840d1882993: a process that dies while it reads a fork's head leaves the
/// ref it fetched the head to. One that somebody may still read stays.
#[tokio::test]
async fn a_scratch_ref_of_a_process_that_is_gone_is_removed() {
    let fixture = fixture().await;
    let head = commit(&fixture.bare, &fixture.main(), "brought from a fork");
    let now = chrono::Utc::now().timestamp();
    let id = "0123456789abcdef0123456789abcdef";
    let in_use = format!("refs/forks/{now}-{id}");
    let of_an_hour_ago = format!("refs/forks/{}-{id}", now - 3600);
    let not_ours = "refs/forks/alice/feature".to_string();
    let left = [
        format!("refs/forks/{}-{id}", now - 2 * 24 * 3600),
        // As they were called before the name told the time.
        format!("refs/forks/{id}"),
    ];
    for name in [&in_use, &of_an_hour_ago, &not_ours]
        .into_iter()
        .chain(&left)
    {
        git(&fixture.bare, &["update-ref", name, &head]);
    }

    fixture.reconcile().await;

    let mut stay = [in_use, of_an_hour_ago, not_ours];
    stay.sort();
    assert_eq!(
        git(
            &fixture.bare,
            &["for-each-ref", "--format=%(refname)", "refs/forks/"]
        ),
        stay.join("\n")
    );
}

/// A scratch ref may be all that holds the head of a pull request older than the
/// refs that keep one: it stays until the head is on such a ref.
#[tokio::test]
async fn a_scratch_ref_stays_until_the_head_it_holds_is_kept() {
    let fixture = fixture().await;
    let head = commit(&fixture.bare, &fixture.main(), "brought from a fork");
    let scratch = "refs/forks/0123456789abcdef0123456789abcdef";
    git(&fixture.bare, &["update-ref", scratch, &head]);
    let pr = fixture.pull_request(1, "open", Some(&head)).await;
    let kept_by = format!("refs/plombir/pr/{}/head", pr.id);
    let left = || {
        git(
            &fixture.bare,
            &["for-each-ref", "--format=%(refname)", "refs/forks/"],
        )
    };

    // Somebody else is writing the ref, as far as git can tell.
    let lock = fixture.bare.join(format!("{kept_by}.lock"));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();
    fixture.reconcile().await;
    assert_eq!(kept(&fixture.bare), "", "the ref was to be refused");
    assert_eq!(left(), scratch);

    std::fs::remove_file(&lock).unwrap();
    fixture.reconcile().await;
    assert_eq!(kept(&fixture.bare), format!("{kept_by} {head}"));
    assert_eq!(left(), "");
}

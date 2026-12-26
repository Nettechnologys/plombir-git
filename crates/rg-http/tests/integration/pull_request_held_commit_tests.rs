//! card_67ac65da9504: the commits of a pull request are on refs of the server's
//! own, so `git gc` may delete what nobody needs without taking them along.
//!
//! Each test drives the server the way people do — a push, the pull request API
//! — then deletes every unreachable object at once, as `git gc --prune=now` in
//! the repository's directory does, and asks for what a pull request must still
//! be able to show.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::{register_full, spawn_test_app_with_db_and_repo_root};

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run_with_env(
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", "held"),
                ("GIT_AUTHOR_EMAIL", "held@example.com"),
                ("GIT_COMMITTER_NAME", "held"),
                ("GIT_COMMITTER_EMAIL", "held@example.com"),
            ],
        )
        .unwrap();
    assert!(
        output.success(),
        "git {args:?}: {}{}",
        output.stdout_str(),
        output.stderr_str()
    );
    output.stdout_str().trim().to_string()
}

fn holds(bare: &Path, commit: &str) -> bool {
    rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["cat-file", "-e", commit], Some(bare))
        .unwrap()
        .success()
}

fn kept_refs(bare: &Path) -> Vec<String> {
    git(
        bare,
        &["for-each-ref", "--format=%(refname)", "refs/plombir/"],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

/// Blocking git shares this runtime with the server it talks to.
async fn on_machine<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("git task")
}

async fn prune(bare: &Path) {
    let bare = bare.to_path_buf();
    on_machine(move || git(&bare, &["gc", "-q", "--prune=now"])).await;
}

struct Person {
    base: String,
    name: &'static str,
    session: String,
    pat: String,
}

impl Person {
    async fn register(base: &str, name: &'static str) -> Self {
        let (session, _) = register_full(base, name, &format!("{name}@example.com")).await;
        let mut person = Self {
            base: base.to_string(),
            name,
            session,
            pat: String::new(),
        };
        let (status, pat) = person
            .api(
                reqwest::Method::POST,
                "/users/tokens",
                Some(serde_json::json!({ "name": "git", "scopes": "repo" })),
            )
            .await;
        assert_eq!(status, 201, "{pat}");
        person.pat = pat["token"].as_str().unwrap().to_string();
        person
    }

    async fn api(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.session);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(serde_json::json!(text)),
        )
    }

    async fn create_repo(&self) {
        let (status, body) = self
            .api(
                reqwest::Method::POST,
                "/repos",
                Some(serde_json::json!({ "name": "proj", "auto_init": true, "readme": "default" })),
            )
            .await;
        assert_eq!(status, 201, "{body}");
    }

    async fn clone_repo(&self, root: &Path, owner: &str) -> PathBuf {
        let address = self.base.trim_start_matches("http://");
        let url = format!(
            "http://{}:{}@{address}/git/{owner}/proj",
            self.name, self.pat
        );
        let (root, dir) = (root.to_path_buf(), format!("{}-{owner}", self.name));
        let work = root.join(&dir);
        on_machine(move || git(&root, &["clone", "-q", &url, &dir])).await;
        work
    }

    async fn open(&self, head: &str) -> i64 {
        let (status, pr) = self
            .api(
                reqwest::Method::POST,
                "/repos/held_owner/proj/pulls",
                Some(serde_json::json!({ "title": head, "head": head, "base": "main" })),
            )
            .await;
        assert_eq!(status, 201, "{pr}");
        pr["number"].as_i64().unwrap()
    }

    async fn head_of(&self, number: i64) -> String {
        let pull = format!("{}/api/v1/repos/held_owner/proj/pulls/{number}", self.base);
        crate::common::head_of(&pull, &self.session).await
    }

    async fn close(&self, number: i64) {
        let (status, body) = self
            .api(
                reqwest::Method::PATCH,
                &format!("/repos/held_owner/proj/pulls/{number}"),
                Some(serde_json::json!({ "state": "closed" })),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    /// The paths of a pull request's diff, or what the server answered instead.
    async fn changed_paths(&self, number: i64) -> Result<Vec<String>, String> {
        let (status, diff) = self
            .api(
                reqwest::Method::GET,
                &format!("/repos/held_owner/proj/pulls/{number}/diff"),
                None,
            )
            .await;
        if status != 200 {
            return Err(format!("{status}: {diff}"));
        }
        Ok(diff["files_changed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].as_str().unwrap().to_string())
            .collect())
    }

    /// Post-push hooks run after the push is answered.
    async fn wait_for_head(&self, number: i64, head: &str) {
        for _ in 0..200 {
            let (status, pr) = self
                .api(
                    reqwest::Method::GET,
                    &format!("/repos/held_owner/proj/pulls/{number}"),
                    None,
                )
                .await;
            assert_eq!(status, 200, "{pr}");
            if pr["head_sha"] == head {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pull request #{number} never moved to {head}");
    }
}

/// Commit `file` on `branch`, started from `main` if it is new, and push it.
async fn push(work: &Path, branch: &str, file: &str, options: &[&str]) -> String {
    let work = work.to_path_buf();
    let (branch, file) = (branch.to_string(), file.to_string());
    let options: Vec<String> = options.iter().map(|option| option.to_string()).collect();
    on_machine(move || {
        std::fs::write(work.join(&file), format!("{file}\n")).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", &file]);
        let refspec = format!("HEAD:refs/heads/{branch}");
        let mut args = vec!["push", "-q"];
        args.extend(options.iter().map(String::as_str));
        args.extend(["origin", &refspec]);
        git(&work, &args);
        git(&work, &["rev-parse", "HEAD"])
    })
    .await
}

async fn in_work(work: &Path, args: &[&str]) {
    let work = work.to_path_buf();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    on_machine(move || git(&work, &args.iter().map(String::as_str).collect::<Vec<_>>())).await;
}

/// The acceptance of the card.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_pull_request_shows_its_diff_after_its_branch_and_garbage_are_gone() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let head = push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    owner.close(number).await;

    in_work(&work, &["push", "-q", "origin", ":feature"]).await;
    let bare = repo_root.join("held_owner/proj.git");
    prune(&bare).await;

    assert!(holds(&bare, &head), "git gc deleted the head");
    assert_eq!(
        owner.changed_paths(number).await,
        Ok(vec!["feature.txt".to_string()])
    );
}

/// A review names the head it was written about, and goes on naming it after
/// the author has replaced that head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_force_push_leaves_the_head_that_was_reviewed() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let first = push(&work, "feature", "first.txt", &[]).await;
    let number = owner.open("feature").await;
    let bare = repo_root.join("held_owner/proj.git");

    // A push that only adds needs no ref for the head it replaces.
    let second = push(&work, "feature", "second.txt", &[]).await;
    owner.wait_for_head(number, &second).await;
    assert_eq!(kept_refs(&bare).len(), 1, "{:?}", kept_refs(&bare));

    let (status, review) = owner
        .api(
            reqwest::Method::POST,
            &format!("/repos/held_owner/proj/pulls/{number}/reviews"),
            Some(serde_json::json!({ "action": "comment", "body": "looked at the second" })),
        )
        .await;
    assert!((200..300).contains(&status), "{review}");

    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    let third = push(&work, "feature", "third.txt", &["--force"]).await;
    owner.wait_for_head(number, &third).await;
    prune(&bare).await;

    for (which, commit) in [("first", &first), ("second", &second), ("third", &third)] {
        assert!(holds(&bare, commit), "git gc deleted the {which} head");
    }
    let refs = kept_refs(&bare);
    assert!(
        refs.iter()
            .any(|name| name.ends_with(&format!("/review/{second}"))),
        "{refs:?}"
    );
}

/// The merge is read back from the tip it was made on and the commit it became,
/// and rewriting the base branch takes both off it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merged_pull_request_shows_its_diff_after_the_base_was_rewritten() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    // The base moves on, so the tip the merge is made on is not the fork point.
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    push(&work, "main", "main.txt", &[]).await;

    let head = owner.head_of(number).await;
    let (status, merged) = owner
        .api(
            reqwest::Method::POST,
            &format!("/repos/held_owner/proj/pulls/{number}/merge"),
            Some(serde_json::json!({ "strategy": "squash", "head_sha": head })),
        )
        .await;
    assert_eq!(status, 200, "{merged}");
    in_work(&work, &["push", "-q", "origin", ":feature"]).await;
    in_work(&work, &["checkout", "-q", "--orphan", "rewritten"]).await;
    push(&work, "main", "rewritten.txt", &["--force"]).await;
    let bare = repo_root.join("held_owner/proj.git");
    prune(&bare).await;

    assert_eq!(
        owner.changed_paths(number).await,
        Ok(vec!["feature.txt".to_string()])
    );
}

/// A fork is somebody else's to rewrite and to delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_from_a_fork_does_not_need_the_fork() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let author = Person::register(&base, "held_author").await;
    let (status, fork) = author
        .api(reqwest::Method::POST, "/repos/held_owner/proj/fork", None)
        .await;
    assert_eq!(status, 201, "{fork}");
    let root = tempfile::tempdir().unwrap();
    let work = author.clone_repo(root.path(), "held_author").await;
    let first = push(&work, "feature", "first.txt", &[]).await;
    let number = author.open("held_author:feature").await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    // Nobody opens the pull request between this push and the end of the fork.
    let second = push(&work, "feature", "second.txt", &["--force"]).await;
    owner.wait_for_head(number, &second).await;
    owner.close(number).await;

    let (status, body) = author
        .api(reqwest::Method::DELETE, "/repos/held_author/proj", None)
        .await;
    assert!((200..300).contains(&status), "{body}");
    let bare = repo_root.join("held_owner/proj.git");
    prune(&bare).await;

    assert!(holds(&bare, &first), "git gc deleted the replaced head");
    assert_eq!(
        owner.changed_paths(number).await,
        Ok(vec!["second.txt".to_string()])
    );
}

/// A pull request's commits are its repository's: a fork made afterwards gets
/// the branches and tags, and what only a pull request holds stays behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_fork_gets_no_commit_that_only_a_pull_request_holds() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let head = push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    owner.close(number).await;
    in_work(&work, &["push", "-q", "origin", ":feature"]).await;
    let bare = repo_root.join("held_owner/proj.git");
    assert_eq!(kept_refs(&bare).len(), 1, "{:?}", kept_refs(&bare));

    let other = Person::register(&base, "held_other").await;
    let (status, fork) = other
        .api(reqwest::Method::POST, "/repos/held_owner/proj/fork", None)
        .await;
    assert_eq!(status, 201, "{fork}");

    let fork = repo_root.join("held_other/proj.git");
    assert!(kept_refs(&fork).is_empty(), "{:?}", kept_refs(&fork));
    assert!(!holds(&fork, &head));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_pull_request_lets_its_commits_go() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let head = push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    in_work(&work, &["push", "-q", "origin", ":feature"]).await;
    let bare = repo_root.join("held_owner/proj.git");
    assert_eq!(kept_refs(&bare).len(), 1, "{:?}", kept_refs(&bare));

    let (status, body) = owner
        .api(
            reqwest::Method::DELETE,
            &format!("/repos/held_owner/proj/pulls/{number}"),
            None,
        )
        .await;
    assert_eq!(status, 204, "{body}");
    prune(&bare).await;

    assert!(kept_refs(&bare).is_empty(), "{:?}", kept_refs(&bare));
    assert!(!holds(&bare, &head));
}

/// Where the only pull request of `bare` keeps its commits.
fn only_pull_request_refs(bare: &Path) -> PathBuf {
    let mut dirs = std::fs::read_dir(bare.join("refs/plombir/pr"))
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let dir = dirs.next().expect("a pull request with refs");
    assert!(dirs.next().is_none(), "more than one pull request");
    dir
}

/// A row that names a commit no ref keeps is a pull request that loses its
/// head with its fork. The push itself was accepted and is not taken back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_head_that_could_not_be_kept_is_not_recorded() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let author = Person::register(&base, "held_author").await;
    let (status, fork) = author
        .api(reqwest::Method::POST, "/repos/held_owner/proj/fork", None)
        .await;
    assert_eq!(status, 201, "{fork}");
    let root = tempfile::tempdir().unwrap();
    let work = author.clone_repo(root.path(), "held_author").await;
    let first = push(&work, "feature", "first.txt", &[]).await;
    let number = author.open("held_author:feature").await;
    owner.wait_for_head(number, &first).await;
    let bare = repo_root.join("held_owner/proj.git");
    let lock = only_pull_request_refs(&bare).join("head.lock");
    std::fs::write(&lock, "").unwrap();

    push(&work, "feature", "second.txt", &[]).await;

    for _ in 0..60 {
        let (_, pr) = owner
            .api(
                reqwest::Method::GET,
                &format!("/repos/held_owner/proj/pulls/{number}"),
                None,
            )
            .await;
        assert_eq!(pr["head_sha"], first.as_str(), "no ref keeps this head");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    std::fs::remove_file(&lock).unwrap();
    let third = push(&work, "feature", "third.txt", &[]).await;
    owner.wait_for_head(number, &third).await;
    prune(&bare).await;
    assert!(holds(&bare, &third));
}

impl Person {
    async fn pull_request(&self, number: i64) -> serde_json::Value {
        let (status, pr) = self
            .api(
                reqwest::Method::GET,
                &format!("/repos/held_owner/proj/pulls/{number}"),
                None,
            )
            .await;
        assert_eq!(status, 200, "{pr}");
        pr
    }

    async fn merge(&self, number: i64, strategy: &str) -> (u16, serde_json::Value) {
        let head = self.head_of(number).await;
        self.api(
            reqwest::Method::POST,
            &format!("/repos/held_owner/proj/pulls/{number}/merge"),
            Some(serde_json::json!({ "strategy": strategy, "head_sha": head })),
        )
        .await
    }
}

/// A merge that cannot be kept does not happen: afterwards it would be too
/// late to say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_could_not_be_kept_does_not_move_the_base() {
    for strategy in ["merge", "squash", "rebase"] {
        let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let owner = Person::register(&base, "held_owner").await;
        owner.create_repo().await;
        let root = tempfile::tempdir().unwrap();
        let work = owner.clone_repo(root.path(), "held_owner").await;
        push(&work, "feature", "feature.txt", &[]).await;
        let number = owner.open("feature").await;
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        let tip = push(&work, "main", "main.txt", &[]).await;
        let bare = repo_root.join("held_owner/proj.git");
        let refs = only_pull_request_refs(&bare);
        let lock = refs.join("merge.lock");
        std::fs::write(&lock, "").unwrap();

        let (status, body) = owner.merge(number, strategy).await;

        assert_ne!(status, 200, "{strategy}: {body}");
        assert_eq!(git(&bare, &["rev-parse", "main"]), tip, "{strategy}");
        assert_eq!(owner.pull_request(number).await["state"], "open");

        std::fs::remove_file(&lock).unwrap();
        let (status, body) = owner.merge(number, strategy).await;
        assert_eq!(status, 200, "{strategy}: {body}");
        let merged = git(&bare, &["rev-parse", "main"]);
        let pr = owner.pull_request(number).await;
        assert_eq!(pr["merge_commit_sha"], merged.as_str(), "{strategy}");
        for (name, commit) in [("merge", &merged), ("base", &tip)] {
            let kept = std::fs::read_to_string(refs.join(name)).unwrap();
            assert_eq!(kept.trim(), commit, "{strategy}: {name}");
        }
    }
}

/// The base branch moved and the row could not be written: what is left to do
/// is the row. Merging again would put a second merge on the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_whose_row_was_lost_is_finished_and_not_repeated() {
    use rg_db::entities::pull_request;
    use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    db.execute_unprepared(
        "CREATE TRIGGER lose_the_merge BEFORE UPDATE OF state ON pull_requests \
         WHEN NEW.state = 'merged' BEGIN SELECT RAISE(ABORT, 'the row is lost'); END",
    )
    .await
    .unwrap();
    let (status, body) = owner.merge(number, "merge").await;
    assert_eq!(status, 200, "{body}");
    let bare = repo_root.join("held_owner/proj.git");
    let merged = git(&bare, &["rev-parse", "main"]);
    assert_eq!(owner.pull_request(number).await["state"], "merging");

    // The claim runs out, as it does for a server that died here.
    db.execute_unprepared("DROP TRIGGER lose_the_merge")
        .await
        .unwrap();
    pull_request::Entity::update_many()
        .col_expr(
            pull_request::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now() - chrono::Duration::hours(1)),
        )
        .filter(pull_request::Column::Number.eq(number))
        .exec(&db)
        .await
        .unwrap();
    // Asked for differently: what counts is the merge that took place.
    let (status, body) = owner.merge(number, "squash").await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["merge_commit_sha"], merged.as_str());
    assert_eq!(git(&bare, &["rev-parse", "main"]), merged, "merged twice");
    let pr = owner.pull_request(number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["merge_commit_sha"], merged.as_str());
    let row = pull_request::Entity::find()
        .filter(pull_request::Column::Number.eq(number))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.merge_strategy.as_deref(), Some("merge"));
}

/// A merge that moved `main` and lost its row, long enough ago for anybody to
/// look after it.
struct LostRow {
    owner: Person,
    db: rg_db::DatabaseConnection,
    repo_root: PathBuf,
    bare: PathBuf,
    number: i64,
    /// `main` before the merge.
    tip: String,
    /// `main` after it.
    merged: String,
}

impl LostRow {
    async fn after(strategy: &str) -> Self {
        use sea_orm::ConnectionTrait;

        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let owner = Person::register(&base, "held_owner").await;
        owner.create_repo().await;
        let root = tempfile::tempdir().unwrap();
        let work = owner.clone_repo(root.path(), "held_owner").await;
        push(&work, "feature", "feature.txt", &[]).await;
        let number = owner.open("feature").await;
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        let tip = push(&work, "main", "main.txt", &[]).await;
        db.execute_unprepared(
            "CREATE TRIGGER lose_the_merge BEFORE UPDATE OF state ON pull_requests \
             WHEN NEW.state = 'merged' BEGIN SELECT RAISE(ABORT, 'the row is lost'); END",
        )
        .await
        .unwrap();
        let (status, body) = owner.merge(number, strategy).await;
        assert_eq!(status, 200, "{strategy}: {body}");
        db.execute_unprepared("DROP TRIGGER lose_the_merge")
            .await
            .unwrap();
        expire_the_claim(&db, number).await;
        let bare = repo_root.join("held_owner/proj.git");
        let merged = git(&bare, &["rev-parse", "main"]);
        assert_ne!(merged, tip);
        assert_eq!(owner.pull_request(number).await["state"], "merging");
        Self {
            owner,
            db,
            repo_root,
            bare,
            number,
            tip,
            merged,
        }
    }

    fn move_main_to(&self, commit: &str) {
        git(&self.bare, &["update-ref", "refs/heads/main", commit]);
    }

    fn main(&self) -> String {
        git(&self.bare, &["rev-parse", "main"])
    }

    /// What the server does by itself from time to time.
    async fn look_after(&self) {
        rg_core::pull_request::settle_stale_merges(&self.db, &self.repo_root, None)
            .await
            .unwrap();
    }
}

async fn expire_the_claim(db: &rg_db::DatabaseConnection, number: i64) {
    use rg_db::entities::pull_request;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    pull_request::Entity::update_many()
        .col_expr(
            pull_request::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now() - chrono::Duration::hours(1)),
        )
        .filter(pull_request::Column::Number.eq(number))
        .exec(db)
        .await
        .unwrap();
}

/// That a merge reached the base branch stays true when the branch is rewritten
/// or deleted afterwards. The work is not put there a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_landed_is_finished_whatever_became_of_the_base_branch() {
    for strategy in ["merge", "squash", "rebase"] {
        let lost = LostRow::after(strategy).await;
        lost.move_main_to(&lost.tip);

        let (status, body) = lost.owner.merge(lost.number, strategy).await;

        assert_eq!(lost.main(), lost.tip, "{strategy}: merged once more");
        assert_eq!(status, 200, "{strategy}: {body}");
        let pr = lost.owner.pull_request(lost.number).await;
        assert_eq!(pr["state"], "merged", "{strategy}");
        assert_eq!(pr["merge_commit_sha"], lost.merged.as_str(), "{strategy}");
    }

    let lost = LostRow::after("merge").await;
    git(&lost.bare, &["update-ref", "-d", "refs/heads/main"]);
    lost.look_after().await;
    let pr = lost.owner.pull_request(lost.number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["merge_commit_sha"], lost.merged.as_str());
}

/// The server died as it moved the branch, and the branch says nothing any more.
/// Whether the work was on it is for a person to decide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_nobody_can_tell_about_waits_for_a_person() {
    let lost = LostRow::after("merge").await;
    let pr_refs = only_pull_request_refs(&lost.bare);
    std::fs::remove_file(pr_refs.join("landed")).ok();
    std::fs::write(pr_refs.join("publishing"), format!("{}\n", lost.merged)).unwrap();
    lost.move_main_to(&lost.tip);

    let (status, body) = lost.owner.merge(lost.number, "merge").await;
    assert_eq!(status, 409, "{body}");
    lost.look_after().await;
    assert_eq!(lost.main(), lost.tip, "merged once more");
    assert_eq!(
        lost.owner.pull_request(lost.number).await["state"],
        "merging"
    );

    let address = format!("/repos/held_owner/proj/pulls/{}", lost.number);
    let (status, body) = lost
        .owner
        .api(
            reqwest::Method::PATCH,
            &address,
            Some(serde_json::json!({ "state": "open" })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = lost.owner.merge(lost.number, "merge").await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(lost.main(), lost.tip);
}

/// The control: the same with the branch still holding the merge is no question.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_the_base_branch_holds_is_finished_without_a_word_that_it_landed() {
    let lost = LostRow::after("merge").await;
    let pr_refs = only_pull_request_refs(&lost.bare);
    std::fs::remove_file(pr_refs.join("landed")).ok();
    std::fs::write(pr_refs.join("publishing"), format!("{}\n", lost.merged)).unwrap();

    lost.look_after().await;

    let pr = lost.owner.pull_request(lost.number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["merge_commit_sha"], lost.merged.as_str());
}

/// Opening a pull request again is how a person answers for a merge nobody can
/// tell about, not a way around one that took place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_whose_merge_landed_is_not_opened_again() {
    let lost = LostRow::after("squash").await;
    lost.move_main_to(&lost.tip);

    let (status, body) = lost
        .owner
        .api(
            reqwest::Method::PATCH,
            &format!("/repos/held_owner/proj/pulls/{}", lost.number),
            Some(serde_json::json!({ "state": "open" })),
        )
        .await;

    assert_eq!(status, 409, "{body}");
    let pr = lost.owner.pull_request(lost.number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["merge_commit_sha"], lost.merged.as_str());
}

/// A merge under way is left alone for as long as it takes. The repository's own
/// hook holds it at the last moment before the branch moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_under_way_is_nobody_elses_however_old_its_claim() {
    use std::os::unix::fs::PermissionsExt;

    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    let tip = push(&work, "main", "main.txt", &[]).await;
    let bare = repo_root.join("held_owner/proj.git");
    let (at_work, go_on) = (root.path().join("at-work"), root.path().join("go-on"));
    let hook = bare.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncat >/dev/null\n: >'{}'\ni=0\n\
             while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done\n",
            at_work.display(),
            go_on.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let meddle = async {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !at_work.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the merge got to its last step");
        expire_the_claim(&db, number).await;
        rg_core::pull_request::settle_stale_merges(&db, &repo_root, None)
            .await
            .unwrap();
        let state = owner.pull_request(number).await["state"].clone();
        let second =
            tokio::time::timeout(Duration::from_secs(20), owner.merge(number, "merge")).await;
        std::fs::write(&go_on, "").unwrap();
        (state, second)
    };
    let ((status, body), (state, second)) = tokio::join!(owner.merge(number, "rebase"), meddle);

    assert_eq!(state, "merging", "taken for one its server left behind");
    let (second_status, second_body) = second.expect("a second merge is refused, not begun");
    assert_eq!(second_status, 409, "{second_body}");
    assert_eq!(status, 200, "{body}");
    let range = format!("{tip}..main");
    assert_eq!(git(&bare, &["rev-list", "--count", &range]), "1");
    let pr = owner.pull_request(number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(
        pr["merge_commit_sha"],
        git(&bare, &["rev-parse", "main"]).as_str()
    );
}

/// The branch moves together with the word that it did, or not at all. A push
/// writes that word after it, and the merge it made stands without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_could_not_be_told_from_an_unfinished_one_does_not_happen() {
    for strategy in ["merge", "squash", "rebase"] {
        let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let owner = Person::register(&base, "held_owner").await;
        owner.create_repo().await;
        let root = tempfile::tempdir().unwrap();
        let work = owner.clone_repo(root.path(), "held_owner").await;
        push(&work, "feature", "feature.txt", &[]).await;
        let number = owner.open("feature").await;
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        let tip = push(&work, "main", "main.txt", &[]).await;
        let bare = repo_root.join("held_owner/proj.git");
        let lock = only_pull_request_refs(&bare).join("landed.lock");
        std::fs::write(&lock, "").unwrap();

        let (status, body) = owner.merge(number, strategy).await;

        if strategy == "rebase" {
            assert_eq!(status, 200, "{body}");
            assert_eq!(owner.pull_request(number).await["state"], "merged");
            continue;
        }
        assert_ne!(status, 200, "{strategy}: {body}");
        assert_eq!(git(&bare, &["rev-parse", "main"]), tip, "{strategy}");
        assert_eq!(owner.pull_request(number).await["state"], "open");
        std::fs::remove_file(&lock).unwrap();
        let (status, body) = owner.merge(number, strategy).await;
        assert_eq!(status, 200, "{strategy}: {body}");
    }
}

/// The tip a pull request was merged onto and the commit it became are its own,
/// and what is behind or after them on the base branch is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_comment_may_name_what_a_merged_pull_request_is_shown_between() {
    for strategy in ["merge", "squash", "rebase"] {
        let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let owner = Person::register(&base, "held_owner").await;
        owner.create_repo().await;
        let root = tempfile::tempdir().unwrap();
        let work = owner.clone_repo(root.path(), "held_owner").await;
        push(&work, "feature", "feature.txt", &[]).await;
        let number = owner.open("feature").await;
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        let behind = push(&work, "main", "behind.txt", &[]).await;
        let tip = push(&work, "main", "main.txt", &[]).await;
        let (status, body) = owner.merge(number, strategy).await;
        assert_eq!(status, 200, "{strategy}: {body}");
        let bare = repo_root.join("held_owner/proj.git");
        let merged = git(&bare, &["rev-parse", "main"]);
        in_work(&work, &["fetch", "-q", "origin"]).await;
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        let after = push(&work, "main", "after.txt", &[]).await;

        for (commit, side, expected) in [
            (&tip, "LEFT", 201),
            (&merged, "RIGHT", 201),
            (&behind, "LEFT", 400),
            (&after, "RIGHT", 400),
        ] {
            let (status, body) = owner
                .api(
                    reqwest::Method::POST,
                    &format!("/repos/held_owner/proj/pulls/{number}/comments"),
                    Some(serde_json::json!({
                        "path": "main.txt", "line": 1, "side": side,
                        "body": "about this", "commit_id": commit,
                    })),
                )
                .await;
            assert_eq!(status, expected, "{strategy}, {side} of {commit}: {body}");
        }
    }
}

/// A review and a comment may name an older commit of their pull request, and
/// nothing else: the server keeps what they name, for as long as they stand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_names_only_commits_of_its_pull_request() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let older = push(&work, "feature", "older.txt", &[]).await;
    let replaced = push(&work, "feature", "replaced.txt", &[]).await;
    let number = owner.open("feature").await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    let elsewhere = push(&work, "elsewhere", "elsewhere.txt", &[]).await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    let head = push(&work, "feature", "head.txt", &["--force"]).await;
    owner.wait_for_head(number, &head).await;

    let send = |kind: &'static str, commit: String| {
        let owner = &owner;
        async move {
            owner
                .api(
                    reqwest::Method::POST,
                    &format!("/repos/held_owner/proj/pulls/{number}/{kind}"),
                    Some(serde_json::json!({
                        "action": "comment",
                        "path": "older.txt",
                        "line": 1,
                        "side": "RIGHT",
                        "body": commit,
                        "commit_id": commit,
                    })),
                )
                .await
        }
    };
    for kind in ["reviews", "comments"] {
        for commit in [&older, &replaced, &head] {
            let (status, body) = send(kind, commit.clone()).await;
            assert_eq!(status, 201, "{kind}: {body}");
            assert_eq!(body["commit_id"], commit.as_str(), "{kind}");
        }
        for commit in [elsewhere.as_str(), &"1".repeat(40), "main", &head[..12]] {
            let (status, body) = send(kind, commit.to_string()).await;
            assert_eq!(status, 400, "{kind} of {commit:?}: {body}");
        }
    }
    let bare = repo_root.join("held_owner/proj.git");
    prune(&bare).await;
    assert!(holds(&bare, &older) && holds(&bare, &replaced));
}

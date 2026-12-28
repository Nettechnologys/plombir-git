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

    async fn edit(&self, number: i64, changes: serde_json::Value) -> (u16, serde_json::Value) {
        self.api(
            reqwest::Method::PATCH,
            &format!("/repos/held_owner/proj/pulls/{number}"),
            Some(changes),
        )
        .await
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

    async fn delete(&self, path: &str) -> (u16, serde_json::Value) {
        self.api(
            reqwest::Method::DELETE,
            &format!("/repos/held_owner/proj/{path}"),
            None,
        )
        .await
    }

    /// Attach a file to `thread`, such as `pulls/1`. Returns where it is read.
    async fn attach(&self, thread: &str) -> String {
        let assets = format!("{thread}/assets");
        let file = reqwest::multipart::Part::bytes(b"evidence".to_vec())
            .file_name("log.txt")
            .mime_str("text/plain")
            .unwrap();
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/v1/repos/held_owner/proj/{assets}",
                self.base
            ))
            .bearer_auth(&self.session)
            .multipart(reqwest::multipart::Form::new().part("attachment", file))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        let attachment: serde_json::Value = response.json().await.unwrap();
        format!("{assets}/{}", attachment["id"])
    }

    /// Attach a file to pull request `number` and one to a review comment on
    /// `file` in it.
    async fn attach_to_pull_request(&self, number: i64, file: &str) -> [String; 2] {
        let (status, comment) = self
            .api(
                reqwest::Method::POST,
                &format!("/repos/held_owner/proj/pulls/{number}/comments"),
                Some(serde_json::json!({
                    "path": file, "line": 1, "side": "RIGHT", "body": "see the log"
                })),
            )
            .await;
        assert_eq!(status, 201, "{comment}");
        [
            self.attach(&format!("pulls/{number}")).await,
            self.attach(&format!("pulls/comments/{}", comment["id"]))
                .await,
        ]
    }

    /// Fails unless every one of `attachments` can still be read.
    async fn still_reads(&self, attachments: &[String], when: &str) {
        for attachment in attachments {
            let response = reqwest::Client::new()
                .get(format!(
                    "{}/api/v1/repos/held_owner/proj/{attachment}",
                    self.base
                ))
                .bearer_auth(&self.session)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{when}: {attachment}");
            assert_eq!(response.text().await.unwrap(), "evidence", "{when}");
        }
    }
}

/// The files of attachments in storage.
fn stored_attachments(repo_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut directories = vec![repo_root.join("attachments")];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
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

/// The row had not caught up with the branch when the server died, and a push of
/// that moment took the head that is kept further. Neither is what was merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_finished_later_names_the_head_that_was_merged() {
    use rg_db::entities::pull_request;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    for strategy in ["merge", "squash", "rebase"] {
        let lost = LostRow::after(strategy).await;
        let head = git(&lost.bare, &["rev-parse", "feature"]);
        pull_request::Entity::update_many()
            .col_expr(
                pull_request::Column::HeadSha,
                sea_orm::sea_query::Expr::value(Some(lost.tip.clone())),
            )
            .filter(pull_request::Column::Number.eq(lost.number))
            .exec(&lost.db)
            .await
            .unwrap();
        std::fs::write(
            only_pull_request_refs(&lost.bare).join("head"),
            format!("{}\n", lost.merged),
        )
        .unwrap();

        lost.look_after().await;

        assert_eq!(
            lost.owner.pull_request(lost.number).await["state"],
            "merged",
            "{strategy}"
        );
        assert_eq!(lost.owner.head_of(lost.number).await, head, "{strategy}");
    }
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

/// The page asks a person only about a merge that nobody can tell about, and
/// not any more once they have answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_says_that_its_merge_waits_for_a_person() {
    let lost = LostRow::after("merge").await;
    let asks = || async {
        lost.owner
            .pull_request(lost.number)
            .await
            .get("merge_undecided")
            .cloned()
    };
    assert_eq!(asks().await, None, "the server settles this one by itself");
    let pr_refs = only_pull_request_refs(&lost.bare);
    std::fs::remove_file(pr_refs.join("landed")).ok();
    std::fs::write(pr_refs.join("publishing"), format!("{}\n", lost.merged)).unwrap();
    assert_eq!(asks().await, None, "the branch holds the merge");
    lost.move_main_to(&lost.tip);

    assert_eq!(asks().await, Some(serde_json::json!(true)));
    lost.owner.close(lost.number).await;
    assert_eq!(asks().await, None);
}

/// The acceptance of card_499ba4060d86: two people merge into one branch at the
/// same moment. One of them may be told to try again; neither hears that the
/// server failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_merges_at_once_are_both_answered() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let bare = repo_root.join("held_owner/proj.git");
    let strategies = ["merge", "squash", "rebase"];
    let mut merged = 0;
    for pair in 0..12 {
        let mut numbers = Vec::new();
        for side in ["a", "b"] {
            let name = format!("{side}{pair}");
            in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
            push(&work, &name, &format!("{name}.txt"), &[]).await;
            numbers.push(owner.open(&name).await);
        }
        let (first, second) = (strategies[pair % 3], strategies[(pair + pair / 3) % 3]);

        let (one, two) = tokio::join!(
            owner.merge(numbers[0], first),
            owner.merge(numbers[1], second)
        );

        for ((status, body), (number, strategy)) in [one, two]
            .into_iter()
            .zip(numbers.into_iter().zip([first, second]))
        {
            if status == 409 {
                let (status, body) = owner.merge(number, strategy).await;
                assert_eq!(status, 200, "pair {pair}, {strategy}, again: {body}");
            } else {
                assert_eq!(status, 200, "pair {pair}, {strategy}: {body}");
            }
            assert_eq!(owner.pull_request(number).await["state"], "merged");
            merged += 1;
        }
    }
    let files = git(&bare, &["ls-tree", "--name-only", "main"]);
    let arrived = files.lines().filter(|file| file.ends_with(".txt")).count();
    assert_eq!(arrived, merged, "{files}");
}

/// card_589d9c711863: a merge that lost the race knows that it was not made, also
/// when a lock keeps its mark where it is. The pull request is open again, and can be
/// merged once the lock is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_lost_the_race_opens_again_though_its_mark_stays() {
    use std::os::unix::fs::PermissionsExt;

    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    let bare = repo_root.join("held_owner/proj.git");
    push(&work, "other", "other.txt", &[]).await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    push(&work, "late", "late.txt", &[]).await;
    let number = owner.open("late").await;
    // Somebody else moves the branch and packs the refs just as the push arrives. A
    // hook may not write refs with git.
    let other = git(&bare, &["rev-parse", "refs/heads/other"]);
    let hook = bare.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let script = format!(
        "#!/bin/sh\ncat >/dev/null\necho {} >refs/heads/main\n: >packed-refs.lock\nexit 1\n",
        other.trim()
    );
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (status, body) = owner.merge(number, "rebase").await;

    assert_eq!(status, 409, "{body}");
    let mark = only_pull_request_refs(&bare).join("publishing");
    assert!(mark.exists(), "the lock was to keep the mark");
    assert_eq!(owner.pull_request(number).await["state"], "open");
    std::fs::remove_file(hook).unwrap();
    std::fs::remove_file(bare.join("packed-refs.lock")).unwrap();
    let (status, body) = owner.merge(number, "rebase").await;
    assert_eq!(status, 200, "{body}");
    let files = git(&bare, &["ls-tree", "--name-only", "main"]);
    assert!(
        files.contains("other.txt") && files.contains("late.txt"),
        "{files}"
    );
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

/// card_4b11c1e21c94: `merged` is where a pull request ends. Opened again it could
/// be merged a second time, and closed it could be opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merged_pull_request_is_neither_opened_nor_closed() {
    let (base, _db, _repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "done", "done.txt", &[]).await;
    let number = owner.open("done").await;
    let (status, body) = owner.merge(number, "merge").await;
    assert_eq!(status, 200, "{body}");
    let merged = owner.pull_request(number).await;

    for state in ["open", "closed"] {
        let (status, body) = owner
            .edit(
                number,
                serde_json::json!({ "state": state, "title": "Again" }),
            )
            .await;
        assert_eq!(status, 409, "{state}: {body}");
        let pr = owner.pull_request(number).await;
        assert_eq!(pr["state"], "merged", "{state}");
        assert_eq!(pr["title"], "done", "{state}: half of a refused request");
        assert_eq!(pr["merge_commit_sha"], merged["merge_commit_sha"]);
        assert_eq!(pr["merged_at"], merged["merged_at"]);
    }

    let (status, body) = owner
        .edit(number, serde_json::json!({ "title": "What it did" }))
        .await;
    assert_eq!(status, 200, "the control: {body}");
    assert_eq!(body["title"], "What it did");
    assert_eq!(body["state"], "merged");
}

/// What `PATCH` of v0.4.6 and older did to a merged pull request.
async fn write_state_over(db: &rg_db::DatabaseConnection, number: i64, state: &str) {
    use rg_db::entities::pull_request;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    pull_request::Entity::update_many()
        .col_expr(
            pull_request::Column::State,
            sea_orm::sea_query::Expr::value(state),
        )
        .filter(pull_request::Column::Number.eq(number))
        .exec(db)
        .await
        .unwrap();
}

/// card_93ff15a6dea0: an earlier version could open or close a pull request that
/// was merged. It is merged all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_opened_after_its_merge_by_an_earlier_version_is_still_merged() {
    use reqwest::Method;
    use sea_orm::{EntityTrait, PaginatorTrait};

    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "done", "done.txt", &[]).await;
    let number = owner.open("done").await;
    let attachments = owner.attach_to_pull_request(number, "done.txt").await;
    let (status, body) = owner.merge(number, "merge").await;
    assert_eq!(status, 200, "{body}");
    let merged = owner.pull_request(number).await;
    let head = owner.head_of(number).await;
    let bare = repo_root.join("held_owner/proj.git");
    let main = git(&bare, &["rev-parse", "main"]);
    let events = || async {
        rg_db::entities::pr_event::Entity::find()
            .count(&db)
            .await
            .unwrap()
    };

    let merge = serde_json::json!({ "strategy": "merge", "head_sha": head });
    let requests = [
        (
            Method::PATCH,
            "",
            Some(serde_json::json!({ "state": "open" })),
        ),
        (
            Method::PATCH,
            "",
            Some(serde_json::json!({ "state": "closed" })),
        ),
        (
            Method::PATCH,
            "",
            Some(serde_json::json!({ "draft": true })),
        ),
        (Method::POST, "/merge", Some(merge.clone())),
        (Method::PUT, "/auto-merge", Some(merge.clone())),
        (Method::PUT, "/merge-queue", Some(merge)),
        (Method::DELETE, "", None),
    ];
    for state in ["open", "closed"] {
        for (method, path, body) in &requests {
            write_state_over(&db, number, state).await;
            let what = format!("{state}: {method} {path} {body:?}");
            let (status, answer) = owner
                .api(
                    method.clone(),
                    &format!("/repos/held_owner/proj/pulls/{number}{path}"),
                    body.clone(),
                )
                .await;
            assert_eq!(status, 409, "{what}: {answer}");
            owner.still_reads(&attachments, &what).await;
            assert_eq!(git(&bare, &["rev-parse", "main"]), main, "{what}");
        }

        write_state_over(&db, number, state).await;
        let events_before = events().await;
        let moved = rg_core::pull_request::settle_stale_merges(&db, &repo_root, None)
            .await
            .unwrap();
        assert!(moved.is_empty(), "{state}: the branch did not move again");
        assert_eq!(owner.pull_request(number).await, merged, "{state}");
        assert_eq!(events().await, events_before, "{state}: told once more");
    }

    // The control: closed and never merged, though its base is known.
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    push(&work, "dropped", "dropped.txt", &[]).await;
    let dropped = owner.open("dropped").await;
    owner.close(dropped).await;
    rg_core::pull_request::settle_stale_merges(&db, &repo_root, None)
        .await
        .unwrap();
    assert_eq!(owner.pull_request(dropped).await["state"], "closed");
    let (status, body) = owner.delete(&format!("pulls/{dropped}")).await;
    assert_eq!(status, 204, "{body}");
}

/// card_999fbe612788: while a pull request is being merged nobody deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_is_not_deleted_while_it_is_being_merged() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    let attachments = owner.attach_to_pull_request(number, "feature.txt").await;
    let id = owner.pull_request(number).await["id"].as_i64().unwrap();

    let merging =
        rg_core::operation_lock::take(&repo_root, rg_core::operation_lock::Subject::Merge(id))
            .await
            .unwrap();
    let (status, body) = owner.delete(&format!("pulls/{number}")).await;
    assert_eq!(status, 409, "{body}");
    owner.still_reads(&attachments, "refused").await;
    drop(merging);

    let (status, body) = owner.delete(&format!("pulls/{number}")).await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(stored_attachments(&repo_root), Vec::<PathBuf>::new());
}

/// The last look at the state is the one that counts, and until then nothing of
/// the pull request is gone. Here it is merged between the two looks, by a server
/// that does not take the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_that_loses_to_a_merge_leaves_the_attachments() {
    use sea_orm::ConnectionTrait;

    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    push(&work, "feature", "feature.txt", &[]).await;
    let number = owner.open("feature").await;
    let attachments = owner.attach_to_pull_request(number, "feature.txt").await;
    for statement in [
        "INSERT INTO merge_queue_entries (repo_id, pr_id, enqueued_by_id, strategy, \
         attempt_number, status, created_at, updated_at) \
         SELECT repo_id, id, author_id, 'merge', 1, 'queued', created_at, created_at \
         FROM pull_requests",
        "CREATE TRIGGER merged_meanwhile AFTER UPDATE OF status ON merge_queue_entries \
         WHEN NEW.status = 'canceled' BEGIN \
         UPDATE pull_requests SET state = 'merged', merged_at = updated_at \
         WHERE id = NEW.pr_id; END",
    ] {
        db.execute_unprepared(statement).await.unwrap();
    }

    let (status, body) = owner.delete(&format!("pulls/{number}")).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(owner.pull_request(number).await["state"], "merged");
    owner.still_reads(&attachments, "merged meanwhile").await;
    assert_eq!(stored_attachments(&repo_root).len(), 2);
}

/// Of a merge and a deletion of the same moment one takes place, and what is
/// left of the pull request is all of it or nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_is_either_merged_or_deleted() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    for round in 0..6 {
        let name = format!("round{round}");
        let file = format!("{name}.txt");
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        push(&work, &name, &file, &[]).await;
        let number = owner.open(&name).await;
        let before = stored_attachments(&repo_root).len();
        let attachments = owner.attach_to_pull_request(number, &file).await;

        let path = format!("pulls/{number}");
        let merge_path = format!("/repos/held_owner/proj/{path}/merge");
        let request = serde_json::json!({
            "strategy": "merge", "head_sha": owner.head_of(number).await
        });
        let ((merge, merge_answer), (delete, delete_answer)) = tokio::join!(
            owner.api(reqwest::Method::POST, &merge_path, Some(request)),
            owner.delete(&path)
        );

        let answers = format!("round {round}: {merge_answer}, {delete_answer}");
        if merge == 200 {
            assert_eq!(delete, 409, "{answers}");
            assert_eq!(owner.pull_request(number).await["state"], "merged");
            owner.still_reads(&attachments, &answers).await;
        } else {
            assert!([404, 409].contains(&merge), "{answers}");
            assert_eq!(delete, 204, "{answers}");
            assert_eq!(stored_attachments(&repo_root).len(), before, "{answers}");
        }
    }
}

/// An interrupted merge that reached the base branch is finished, not deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_pull_request_whose_merge_lost_its_row_finishes_the_merge() {
    let lost = LostRow::after("merge").await;

    let (status, body) = lost.owner.delete(&format!("pulls/{}", lost.number)).await;

    assert_eq!(status, 409, "{body}");
    let pr = lost.owner.pull_request(lost.number).await;
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["merge_commit_sha"], lost.merged.as_str());
    assert_eq!(lost.main(), lost.merged);
}

/// Whichever of the two is served first, a pull request that was merged says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_a_pull_request_does_not_undo_a_merge_of_the_same_moment() {
    let (base, _db, _repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let owner = Person::register(&base, "held_owner").await;
    owner.create_repo().await;
    let root = tempfile::tempdir().unwrap();
    let work = owner.clone_repo(root.path(), "held_owner").await;
    for round in 0..8 {
        let name = format!("round{round}");
        in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
        push(&work, &name, &format!("{name}.txt"), &[]).await;
        let number = owner.open(&name).await;

        let ((merge, merge_answer), (open, open_answer)) = tokio::join!(
            owner.merge(number, "merge"),
            owner.edit(number, serde_json::json!({ "state": "open" }))
        );

        assert!([200, 409].contains(&merge), "{round}: {merge_answer}");
        assert!([200, 409].contains(&open), "{round}: {open_answer}");
        let expected = if merge == 200 { "merged" } else { "open" };
        assert_eq!(
            owner.pull_request(number).await["state"],
            expected,
            "round {round}: merge {merge}, open {open}"
        );
    }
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
        let state = owner.pull_request(number).await;
        let second =
            tokio::time::timeout(Duration::from_secs(20), owner.merge(number, "merge")).await;
        std::fs::write(&go_on, "").unwrap();
        (state, second)
    };
    let ((status, body), (state, second)) = tokio::join!(owner.merge(number, "rebase"), meddle);

    assert_eq!(
        state["state"], "merging",
        "taken for one its server left behind"
    );
    assert_eq!(state.get("merge_undecided"), None, "it is under way");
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

/// A repository whose `main` takes a pull request once somebody else approved it.
struct Reviewed {
    owner: Person,
    reviewer: Person,
    db: rg_db::DatabaseConnection,
    root: tempfile::TempDir,
    repo_root: PathBuf,
}

impl Reviewed {
    async fn new() -> Self {
        use reqwest::Method;

        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let owner = Person::register(&base, "held_owner").await;
        owner.create_repo().await;
        let reviewer = Person::register(&base, "held_reviewer").await;
        for (path, body) in [
            (
                "/collaborators",
                serde_json::json!({ "username": "held_reviewer", "permission": "write" }),
            ),
            (
                "/branches/protection",
                serde_json::json!({
                    "branch_name": "main", "require_pr": true,
                    "require_approval": true, "required_approvals": 1,
                }),
            ),
            // Its deliveries say that the hooks of a push are through with it.
            (
                "/hooks",
                serde_json::json!({
                    "url": "https://hooks.example.invalid/x",
                    "events": ["push", "pull_request.synchronize"],
                }),
            ),
        ] {
            let (status, answer) = owner
                .api(
                    Method::POST,
                    &format!("/repos/held_owner/proj{path}"),
                    Some(body),
                )
                .await;
            assert!((200..300).contains(&status), "{path}: {answer}");
        }
        Self {
            owner,
            reviewer,
            db,
            root: tempfile::tempdir().unwrap(),
            repo_root,
        }
    }

    async fn deliveries(&self, event: &str) -> Vec<serde_json::Value> {
        use rg_db::entities::webhook_delivery::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

        Entity::find()
            .filter(Column::Event.eq(event))
            .all(&self.db)
            .await
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row.request_payload.as_deref().unwrap()).unwrap())
            .collect()
    }

    /// The hooks of a push see to the pull requests before they announce it.
    async fn wait_until_followed(&self, commit: &str) {
        for _ in 0..200 {
            if self
                .deliveries("push")
                .await
                .iter()
                .any(|push| push["after"] == commit)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the push of {commit} was never announced");
    }

    async fn approve(&self, number: i64, head: &str) {
        let (status, body) = self
            .reviewer
            .api(
                reqwest::Method::POST,
                &format!("/repos/held_owner/proj/pulls/{number}/reviews"),
                Some(serde_json::json!({ "action": "approve", "commit_id": head })),
            )
            .await;
        assert_eq!(status, 201, "{body}");
    }

    async fn auto_merge(&self, number: i64, head: &str) {
        let (status, body) = self
            .owner
            .api(
                reqwest::Method::PUT,
                &format!("/repos/held_owner/proj/pulls/{number}/auto-merge"),
                Some(serde_json::json!({ "strategy": "merge", "head_sha": head })),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    async fn reopen(&self, number: i64) -> serde_json::Value {
        let (status, pr) = self
            .owner
            .edit(number, serde_json::json!({ "state": "open" }))
            .await;
        assert_eq!(status, 200, "{pr}");
        pr
    }
}

/// card_1bfccf149f49: the branch went on while the pull request was closed. Open
/// again, it is about what the branch holds now, and what was agreed to before
/// does not count for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_opened_again_is_at_the_tip_of_its_branch() {
    let forge = Reviewed::new().await;
    let owner = &forge.owner;
    let work = owner.clone_repo(forge.root.path(), "held_owner").await;
    let old = push(&work, "feature", "old.txt", &[]).await;
    let number = owner.open("feature").await;
    // It would merge with one approval, and the approval comes when it is closed
    // already.
    forge.auto_merge(number, &old).await;
    owner.close(number).await;
    let new = push(&work, "feature", "new.txt", &[]).await;
    forge.wait_until_followed(&new).await;
    assert_eq!(
        owner.head_of(number).await,
        old,
        "closed, it stays as it was"
    );

    let opened = forge.reopen(number).await;
    assert_eq!(opened["head_sha"], new.as_str(), "{opened}");
    assert_eq!(opened["auto_merge_enabled"], false, "{opened}");
    assert_eq!(owner.head_of(number).await, new);
    assert_eq!(
        owner.changed_paths(number).await,
        Ok(vec!["new.txt".to_string(), "old.txt".to_string()])
    );
    let told = forge.deliveries("pull_request.synchronize").await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["head_sha"], new.as_str(), "{told:?}");
    assert_eq!(told[0]["sender"]["login"], "held_owner", "{told:?}");

    // Approved, but nobody asked for the merge of what it is now.
    forge.approve(number, &new).await;
    let pr = owner.pull_request(number).await;
    assert_eq!(pr["state"], "open", "{pr}");
    let (status, body) = owner.merge(number, "merge").await;
    assert_eq!(status, 200, "{body}");
}

/// A push that comes as soon as the pull request is open brings it to the tip first. What
/// is answered, and built, is the head it has then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_opened_again_is_answered_with_the_head_a_push_gave_it() {
    use sea_orm::ConnectionTrait;

    let forge = Reviewed::new().await;
    let owner = &forge.owner;
    let work = owner.clone_repo(forge.root.path(), "held_owner").await;
    let old = push(&work, "feature", "old.txt", &[]).await;
    let number = owner.open("feature").await;
    owner.close(number).await;
    let new = push(&work, "feature", "new.txt", &[]).await;
    forge.wait_until_followed(&new).await;
    // The push writes the head in the moment the opening is about to, which finds
    // nothing to change then.
    forge
        .db
        .execute_unprepared(&format!(
            "CREATE TRIGGER a_push_was_first BEFORE UPDATE OF head_sha ON pull_requests \
             WHEN OLD.head_sha = '{old}' AND NEW.head_sha = '{new}' BEGIN \
             UPDATE pull_requests SET head_sha = NEW.head_sha WHERE id = NEW.id; \
             SELECT RAISE(IGNORE); END"
        ))
        .await
        .unwrap();

    let opened = forge.reopen(number).await;
    assert_eq!(opened["head_sha"], new.as_str(), "{opened}");
    assert_eq!(owner.head_of(number).await, new);
    // Whoever pushed it has told.
    let told = forge.deliveries("pull_request.synchronize").await;
    assert!(told.is_empty(), "{told:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_does_not_outlive_the_head_it_was_given_for() {
    let forge = Reviewed::new().await;
    let owner = &forge.owner;
    let work = owner.clone_repo(forge.root.path(), "held_owner").await;
    let old = push(&work, "feature", "old.txt", &[]).await;
    let number = owner.open("feature").await;
    forge.approve(number, &old).await;
    owner.close(number).await;
    let new = push(&work, "feature", "new.txt", &[]).await;
    forge.wait_until_followed(&new).await;
    forge.reopen(number).await;

    // Neither for whoever saw the old head nor for whoever sees the new one.
    for head in [&old, &new] {
        let (status, body) = owner
            .api(
                reqwest::Method::POST,
                &format!("/repos/held_owner/proj/pulls/{number}/merge"),
                Some(serde_json::json!({ "strategy": "merge", "head_sha": head })),
            )
            .await;
        assert!([403, 409, 422].contains(&status), "{head}: {status} {body}");
    }
    let bare = forge.repo_root.join("held_owner/proj.git");
    assert!(!git(&bare, &["log", "--format=%H", "main"]).contains(&new));

    forge.approve(number, &new).await;
    let (status, body) = owner.merge(number, "merge").await;
    assert_eq!(status, 200, "the control: {body}");
}

/// The branch of a fork, which nobody writes to the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_from_a_fork_opened_again_is_at_the_tip_of_its_branch() {
    let forge = Reviewed::new().await;
    let author = Person::register(&forge.owner.base, "held_author").await;
    let (status, fork) = author
        .api(reqwest::Method::POST, "/repos/held_owner/proj/fork", None)
        .await;
    assert_eq!(status, 201, "{fork}");
    let work = author.clone_repo(forge.root.path(), "held_author").await;
    let old = push(&work, "feature", "old.txt", &[]).await;
    let number = author.open("held_author:feature").await;
    forge.approve(number, &old).await;
    forge.owner.close(number).await;
    in_work(&work, &["reset", "-q", "--hard", "origin/main"]).await;
    let new = push(&work, "feature", "new.txt", &["--force"]).await;

    let bare = forge.repo_root.join("held_owner/proj.git");
    // Its hooks are the fork's, and find no open pull request whenever they run.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let opened = forge.reopen(number).await;
    assert_eq!(opened["head_sha"], new.as_str(), "{opened}");
    prune(&bare).await;
    assert!(holds(&bare, &new), "nothing keeps the new head");
    assert!(
        holds(&bare, &old),
        "nothing keeps the head that was reviewed"
    );
    assert_eq!(
        forge.owner.changed_paths(number).await,
        Ok(vec!["new.txt".to_string()])
    );
    let (status, body) = forge.owner.merge(number, "merge").await;
    assert!([403, 409, 422].contains(&status), "{status} {body}");
}

/// Somebody asks for auto-merge right after the opening, and sees the old head still.
/// That does not count for what the branch of a fork holds by then, as for any push to
/// one. For the branch of somebody who may write here it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_merge_asked_for_while_a_pull_request_is_opened_is_not_for_a_forks_new_head() {
    use sea_orm::ConnectionTrait;

    let forge = Reviewed::new().await;
    let author = Person::register(&forge.owner.base, "held_author").await;
    let (status, fork) = author
        .api(reqwest::Method::POST, "/repos/held_owner/proj/fork", None)
        .await;
    assert_eq!(status, 201, "{fork}");
    forge
        .db
        .execute_unprepared(
            "CREATE TRIGGER asked_at_once AFTER UPDATE OF state ON pull_requests \
             WHEN OLD.state = 'closed' AND NEW.state = 'open' BEGIN \
             UPDATE pull_requests SET auto_merge_enabled = 1, auto_merge_strategy = 'merge', \
             auto_merge_enabled_by_id = (SELECT owner_id FROM repositories WHERE id = NEW.repo_id), \
             auto_merge_enabled_at = NEW.updated_at WHERE id = NEW.id; END",
        )
        .await
        .unwrap();
    for (person, name, head, stays) in [
        (&author, "held_author", "held_author:feature", false),
        (&forge.owner, "held_owner", "feature", true),
    ] {
        let work = person.clone_repo(forge.root.path(), name).await;
        push(&work, "feature", "old.txt", &[]).await;
        let number = person.open(head).await;
        forge.owner.close(number).await;
        let new = push(&work, "feature", "new.txt", &[]).await;
        // As above: a fork's hooks announce nothing here.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let opened = forge.reopen(number).await;
        assert_eq!(opened["head_sha"], new.as_str(), "{head}: {opened}");
        assert_eq!(opened["auto_merge_enabled"], stays, "{head}: {opened}");
    }
}

/// Without its branch a pull request shows what it had. It cannot be merged, and
/// goes on with the branch once there is one again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_opened_again_without_its_branch_keeps_its_head() {
    let forge = Reviewed::new().await;
    let owner = &forge.owner;
    let work = owner.clone_repo(forge.root.path(), "held_owner").await;
    let old = push(&work, "feature", "old.txt", &[]).await;
    let number = owner.open("feature").await;
    forge.approve(number, &old).await;
    owner.close(number).await;
    in_work(&work, &["push", "-q", "origin", ":feature"]).await;
    forge.wait_until_followed(&"0".repeat(40)).await;

    let opened = forge.reopen(number).await;
    assert_eq!(opened["head_sha"], old.as_str(), "{opened}");
    let (status, body) = owner.merge(number, "merge").await;
    assert!([404, 409, 422].contains(&status), "{status} {body}");
    assert_eq!(owner.pull_request(number).await["state"], "open");

    let new = push(&work, "feature", "new.txt", &[]).await;
    owner.wait_for_head(number, &new).await;
}

//! Which branch an edit is committed to, and what a branch it creates starts
//! from (card_843fb75f436b).
//!
//! The contents API created whatever branch it was given, always from the
//! default one. Editing a file while looking at the tag `v1.0` made a *branch*
//! `v1.0`, which hid the tag; at a commit, a branch named by its id, which hid
//! the commit from its own permanent links. An edit of a file of `develop`
//! saved to a new branch was judged against `main`. And `mian` was one more
//! branch.

use std::path::{Path, PathBuf};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_repo_root};

const OWNER: &str = "target-owner";
const REPO: &str = "target-repo";

struct Fixture {
    base: String,
    token: String,
    bare: PathBuf,
    /// The tip of `main`.
    main: String,
    /// The tip of `develop`, a commit away from `main`.
    develop: String,
    /// The commit of the tag `v1.0`, which `main` has moved on from.
    tagged: String,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(args, Some(repo))
        .expect("git runs");
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

impl Fixture {
    async fn start() -> Self {
        let (base, repo_root) = spawn_test_app_with_repo_root().await;
        let (token, _) = register_full(&base, OWNER, "target@example.com").await;
        create_repo(&base, &token, REPO).await;
        let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));

        let worktree = tempfile::tempdir().expect("tempdir");
        let work = worktree.path();
        git(work, &["init", "-q", "-b", "main"]);
        git(work, &["config", "user.name", "Seed"]);
        git(work, &["config", "user.email", "seed@example.test"]);
        let commit = |file: &str, content: &str| {
            std::fs::write(work.join(file), content).expect("write");
            git(work, &["add", "."]);
            git(work, &["commit", "-q", "-m", content]);
            git(work, &["rev-parse", "HEAD"])
        };
        let tagged = commit("README.md", "one\n");
        git(work, &["tag", "v1.0"]);
        let main = commit("README.md", "two\n");
        git(work, &["checkout", "-q", "-b", "develop"]);
        let develop = commit("dev.md", "only on develop\n");
        let bare_arg = bare.to_string_lossy();
        git(
            work,
            &["push", "-q", &bare_arg, "main", "develop", "refs/tags/v1.0"],
        );

        Self {
            base,
            token,
            bare,
            main,
            develop,
            tagged,
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = reqwest::Client::new()
            .request(
                method,
                format!("{}/api/v1/repos/{OWNER}/{REPO}{path}", self.base),
            )
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("request");
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    /// Save `path` as read at `from` to `branch`; `sha` is the file's there.
    async fn save(&self, path: &str, branch: &str, from: Option<&str>) -> (StatusCode, Value) {
        let sha = from.map(|from| git(&self.bare, &["rev-parse", &format!("{from}:{path}")]));
        self.call(
            Method::POST,
            &format!("/contents/{path}"),
            Some(json!({
                "branch": branch, "from": from, "sha": sha,
                "content": "edited\n", "message": "edit",
            })),
        )
        .await
    }

    fn branches(&self) -> Vec<String> {
        git(
            &self.bare,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn parent_of(&self, branch: &str) -> String {
        git(&self.bare, &["rev-parse", &format!("refs/heads/{branch}^")])
    }
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_misspelt_branch_is_refused_and_not_created() {
    let f = Fixture::start().await;
    let (status, body) = f
        .call(
            Method::POST,
            "/contents/new.md",
            Some(json!({ "branch": "mian", "content": "x\n", "message": "add" })),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(
        message(&body).contains("'mian' does not exist"),
        "the reason names the branch: {body}"
    );

    let sha = git(&f.bare, &["rev-parse", "main:README.md"]);
    let (status, body) = f
        .call(
            Method::DELETE,
            &format!("/contents/README.md?branch=mian&message=drop&sha={sha}"),
            None,
        )
        .await;
    assert_eq!(status, 404, "{body}");
    assert!(message(&body).contains("branch"), "{body}");
    assert_eq!(f.branches(), ["develop", "main"]);
}

#[tokio::test]
async fn a_new_branch_starts_from_what_the_author_was_looking_at() {
    let f = Fixture::start().await;
    for (path, branch, from, start) in [
        // A file the default branch does not have.
        ("dev.md", "from-branch", "develop", &f.develop),
        // A file that reads otherwise on the default branch.
        ("README.md", "from-tag", "v1.0", &f.tagged),
        ("README.md", "from-commit", f.tagged.as_str(), &f.tagged),
        // The commit the default branch is at.
        ("README.md", "from-main", "main", &f.main),
    ] {
        let (status, body) = f.save(path, branch, Some(from)).await;
        assert_eq!(status, 200, "{branch}: {body}");
        assert_eq!(&f.parent_of(branch), start, "{branch}");
        assert_eq!(
            git(
                &f.bare,
                &[
                    "diff",
                    "--name-status",
                    start,
                    &format!("refs/heads/{branch}")
                ]
            ),
            format!("M\t{path}"),
            "the edit of {branch} touches the one file"
        );
    }

    let hidden = git(
        &f.bare,
        &[
            "-c",
            "user.name=Hidden",
            "-c",
            "user.email=hidden@example.test",
            "commit-tree",
            "-m",
            "reachable from no ref",
            "main^{tree}",
        ],
    );
    for from in ["no-such-ref", hidden.as_str()] {
        let (status, body) = f
            .call(
                Method::POST,
                "/contents/new.md",
                Some(json!({
                    "branch": "from-nowhere", "from": from, "content": "x\n", "message": "add",
                })),
            )
            .await;
        assert_eq!(status, 400, "from {from}: {body}");
    }
    assert!(!f.branches().contains(&"from-nowhere".to_string()));
}

/// card_033274aa098f: an edit waits while unused objects are deleted, and what it
/// is to start from can go meanwhile. What only that needed goes with it.
#[tokio::test]
async fn a_new_branch_does_not_start_from_what_went_while_it_waited() {
    use rg_core::operation_lock::{take_if_free, Subject};

    let f = Fixture::start().await;
    git(&f.bare, &["update-ref", "refs/heads/candidate", &f.develop]);
    git(&f.bare, &["update-ref", "-d", "refs/heads/develop"]);
    let (_, repository) = f.call(Method::GET, "", None).await;
    let id = repository["id"].as_i64().expect("the id of the repository");
    let repo_root = f.bare.ancestors().nth(2).unwrap();
    let deletion = take_if_free(repo_root, Subject::Objects(id)).await.unwrap();
    let edit = f.call(
        Method::POST,
        "/contents/new.md",
        Some(json!({
            "branch": "late", "from": "candidate", "content": "x\n", "message": "add",
        })),
    );
    let mut edit = std::pin::pin!(edit);
    let early = tokio::time::timeout(std::time::Duration::from_secs(2), &mut edit).await;
    assert!(early.is_err(), "it did not wait: {early:?}");
    git(&f.bare, &["update-ref", "-d", "refs/heads/candidate"]);
    drop(deletion.expect("nobody else is at work"));
    let (status, body) = edit.await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(f.branches(), ["main"]);
}

/// Naming a start says "this branch is new". One that is there already is not
/// the one the author meant.
#[tokio::test]
async fn a_start_given_for_a_branch_that_exists_is_refused() {
    let f = Fixture::start().await;
    let (status, body) = f.save("README.md", "develop", Some("main")).await;
    assert_eq!(status, 409, "{body}");
    assert!(message(&body).contains("already exists"), "{body}");
    assert_eq!(git(&f.bare, &["rev-parse", "develop"]), f.develop);
}

#[tokio::test]
async fn no_branch_is_named_like_a_tag_or_a_commit() {
    let f = Fixture::start().await;
    for from in [None, Some("v1.0")] {
        let (status, body) = f.save("README.md", "v1.0", from).await;
        assert_eq!(status, 409, "from {from:?}: {body}");
        assert!(message(&body).contains("is a tag"), "{body}");
    }
    let other_hash = "a".repeat(64);
    for branch in [f.tagged.as_str(), other_hash.as_str()] {
        for from in [None, Some("v1.0")] {
            let (status, body) = f.save("README.md", branch, from).await;
            assert_eq!(status, 400, "{branch} from {from:?}: {body}");
            assert!(message(&body).contains("commit id"), "{body}");
        }
    }

    for (name, expected) in [("v1.0", 409), (f.tagged.as_str(), 400)] {
        let (status, body) = f
            .call(
                Method::POST,
                "/branches",
                Some(json!({ "name": name, "from": "main" })),
            )
            .await;
        assert_eq!(status, expected, "POST /branches {name}: {body}");
    }
    assert_eq!(f.branches(), ["develop", "main"]);
}

/// Such a branch may be there from before, or from a push. The permanent link
/// still reads the commit it names.
#[tokio::test]
async fn a_full_commit_id_is_the_commit_whatever_a_branch_is_called() {
    let f = Fixture::start().await;
    git(
        &f.bare,
        &["update-ref", &format!("refs/heads/{}", f.tagged), &f.main],
    );
    let (status, blob) = f
        .call(
            Method::GET,
            &format!("/blob/README.md?ref={}", f.tagged),
            None,
        )
        .await;
    assert_eq!(status, 200, "{blob}");
    assert_eq!(blob["content"], "one\n");

    let (status, compared) = f
        .call(
            Method::GET,
            &format!("/compare?base={}&head=main", f.tagged),
            None,
        )
        .await;
    assert_eq!(status, 200, "{compared}");
    assert_eq!(compared["total_commits"], 1, "{compared}");
}
